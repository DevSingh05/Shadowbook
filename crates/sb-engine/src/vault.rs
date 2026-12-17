//! Vaults (`createVault`, `vaultTransfer`, `vaultModify`, `vaultDistribute`).
//!
//! A vault is an ordinary paper account with no key: its leader trades it by putting the
//! vault's address in `vaultAddress` (the server routes that, as for sub-accounts), and anyone
//! deposits USDC of the first perp dex into it for a share of its equity. The engine keeps the
//! shares, each holder's cost basis and lockup, and applies the rules of the Hyperliquid docs
//! (hypercore/vaults, read 2026-12-16):
//!
//! - the leader opens the vault with at least 100 USDC (`initialUsd`);
//! - a deposit can be withdrawn one day after the holder's latest deposit;
//! - on a withdrawal the leader takes 10% of the profit withdrawn (`leaderCommission` 0.1 on
//!   live user vaults); the holder receives exactly the amount asked for and the profit share is
//!   taken from the holder's remaining value on top of it, and stays in the vault as the
//!   leader's shares;
//! - the leader keeps at least 5% of the vault;
//! - vaults trade validator-operated perps only (no spot, HIP-3 or outcome markets).
//!
//! Equity is the vault account's value on the first perp dex. Addresses are chosen by the
//! caller ([`Command::CreateVault`](crate::Command::CreateVault) carries one), so a replay
//! creates the same vaults.

use std::collections::BTreeMap;

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::engine::{Account, Engine};
use crate::policy;
use crate::types::{CommandOutcome, Effect, Oid, OrderStatus, RejectReason};
use sb_core::{Address, TimeMs};

/// One vault.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Vault {
    /// The account that created it and trades it.
    pub leader: Address,
    /// Name, 3 to 50 characters.
    pub name: String,
    /// Description, 10 to 250 characters.
    pub description: String,
    /// Creation time.
    pub created_ms: TimeMs,
    /// Whether others may deposit (`vaultModify`).
    pub allow_deposits: bool,
    /// `vaultModify` flag, reported in `vaultDetails`.
    pub always_close_on_withdraw: bool,
    /// Shares outstanding.
    pub total_shares: Decimal,
    /// Holders by address, the leader included.
    pub holders: BTreeMap<Address, VaultHolding>,
}

/// One holder's part of a vault.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultHolding {
    /// Shares held.
    pub shares: Decimal,
    /// USDC paid in for the shares still held.
    pub basis: Decimal,
    /// Profit or loss already taken out (withdrawals and distributions, after the leader's
    /// share).
    pub realized: Decimal,
    /// First deposit.
    pub entry_ms: TimeMs,
    /// No withdrawal before this time.
    pub lockup_until: TimeMs,
    /// USDC paid by the latest withdrawal (what a full `usd: 0` withdrawal came to).
    #[serde(default, skip_serializing_if = "Decimal::is_zero")]
    pub last_withdrawal: Decimal,
}

/// A holder's position valued at the vault's current equity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HolderValue {
    /// The holder.
    pub user: Address,
    /// Value of the shares.
    pub equity: Decimal,
    /// `equity - basis`.
    pub pnl: Decimal,
    /// `pnl` plus what was realized before.
    pub all_time_pnl: Decimal,
    /// First deposit.
    pub entry_ms: TimeMs,
    /// No withdrawal before this time.
    pub lockup_until: TimeMs,
    /// Most this holder can receive now (after the leader's profit share, within what the
    /// vault can release, and for the leader within the 5% floor).
    pub max_withdrawable: Decimal,
}

impl Engine {
    /// The vault at `address`.
    pub fn vault(&self, address: &str) -> Option<&Vault> {
        self.vaults.get(address)
    }

    /// Every vault by address.
    pub fn vaults(&self) -> &BTreeMap<Address, Vault> {
        &self.vaults
    }

    /// The vault account's equity: its value on the first perp dex.
    pub fn vault_equity(&self, address: &str) -> Decimal {
        self.accounts
            .get(address)
            .map_or(Decimal::ZERO, |a| self.totals_in(a, "").account_value())
    }

    /// What the vault account can release now (its transferable USDC on the first dex).
    pub fn vault_releasable(&self, address: &str) -> Decimal {
        self.accounts
            .get(address)
            .map_or(Decimal::ZERO, |a| {
                self.totals_in(a, "").cross_transferable()
            })
            .max(Decimal::ZERO)
    }

    /// Every holder of `vault` valued now, the leader first, then by address.
    pub fn vault_holders(&self, vault: &str) -> Vec<HolderValue> {
        let Some(v) = self.vaults.get(vault) else {
            return Vec::new();
        };
        let equity = self.vault_equity(vault);
        let releasable = self.vault_releasable(vault);
        let mut out: Vec<HolderValue> = v
            .holders
            .iter()
            .filter(|(_, h)| h.shares > Decimal::ZERO)
            .map(|(user, h)| {
                let value = share_value(h.shares, v.total_shares, equity);
                let pnl = value - h.basis;
                let max = if *user == v.leader {
                    // Keep 5% of what stays: (s - x) >= 5% (T - x) with x in equity terms.
                    let floor = (value - policy::VAULT_LEADER_MIN_FRACTION * equity)
                        / (Decimal::ONE - policy::VAULT_LEADER_MIN_FRACTION);
                    floor.max(Decimal::ZERO)
                } else {
                    value * (Decimal::ONE - commission_rate(value, h.basis))
                };
                HolderValue {
                    user: user.clone(),
                    equity: value,
                    pnl,
                    all_time_pnl: pnl + h.realized,
                    entry_ms: h.entry_ms,
                    lockup_until: h.lockup_until,
                    max_withdrawable: max.min(releasable).max(Decimal::ZERO),
                }
            })
            .collect();
        out.sort_by_key(|h| h.user != v.leader);
        out
    }

    /// The vaults `user` holds shares of: `(vault, value, lockup end)`.
    pub fn vault_equities_of(&self, user: &str) -> Vec<(&str, Decimal, TimeMs)> {
        self.vaults
            .iter()
            .filter_map(|(addr, v)| {
                let h = v.holders.get(user).filter(|h| h.shares > Decimal::ZERO)?;
                let value = share_value(h.shares, v.total_shares, self.vault_equity(addr));
                Some((addr.as_str(), value, h.lockup_until))
            })
            .collect()
    }

    /// `createVault` for `leader`: open `vault` with `initial` USDC of the leader's.
    pub(crate) fn create_vault(
        &mut self,
        leader: &Address,
        vault: Address,
        name: String,
        description: String,
        initial: Decimal,
    ) -> CommandOutcome {
        let n = name.chars().count();
        if n < policy::VAULT_NAME_MIN_CHARS {
            return CommandOutcome::Error(policy::ERR_VAULT_NAME.into());
        }
        if n > policy::VAULT_NAME_MAX_CHARS {
            return CommandOutcome::Error(policy::ERR_VAULT_NAME_LONG.into());
        }
        let d = description.chars().count();
        if d < policy::VAULT_DESCRIPTION_MIN_CHARS {
            return CommandOutcome::Error(policy::ERR_VAULT_DESCRIPTION.into());
        }
        if d > policy::VAULT_DESCRIPTION_MAX_CHARS {
            return CommandOutcome::Error(policy::ERR_VAULT_DESCRIPTION_LONG.into());
        }
        if initial < policy::VAULT_MIN_CREATE_USD || initial > policy::MAX_MAGNITUDE {
            return CommandOutcome::Error(policy::ERR_VAULT_INITIAL.into());
        }
        if self.vaults.contains_key(leader) {
            return CommandOutcome::Error(policy::ERR_VAULT_ACTION_BY_VAULT.into());
        }
        if vault == *leader
            || self.accounts.contains_key(&vault)
            || self.agents.contains_key(&vault)
        {
            return CommandOutcome::Error(policy::ERR_VAULT_ADDRESS_TAKEN.into());
        }
        let fee = self.config.vault_create_fee;
        let Some(source) = self.accounts.get(leader) else {
            return CommandOutcome::Error(policy::ERR_VAULT_CREATE_BALANCE.into());
        };
        if initial + fee > self.totals_in(source, "").cross_transferable() {
            return CommandOutcome::Error(policy::ERR_VAULT_CREATE_BALANCE.into());
        }
        let before = self.challenge_equity(leader);
        if let Some(a) = self.accounts.get_mut(leader) {
            *a.cash_mut("") -= initial + fee;
        }
        let mut vault_account = Account::default();
        *vault_account.cash_mut("") += initial;
        self.accounts.insert(vault.clone(), vault_account);
        let now = self.now;
        self.vaults.insert(
            vault,
            Vault {
                leader: leader.clone(),
                name,
                description,
                created_ms: now,
                allow_deposits: true,
                always_close_on_withdraw: false,
                total_shares: initial,
                holders: BTreeMap::from([(
                    leader.clone(),
                    VaultHolding {
                        shares: initial,
                        basis: initial,
                        realized: Decimal::ZERO,
                        entry_ms: now,
                        lockup_until: now,
                        last_withdrawal: Decimal::ZERO,
                    },
                )]),
            },
        );
        self.after_flow(leader, before);
        CommandOutcome::Default
    }

    /// `vaultTransfer` by `user`: deposit `amount` USDC into `vault`, or withdraw `amount`.
    /// A withdrawal of 0 takes everything the holder has ("`usd: 0` as a full-withdrawal
    /// sentinel", nktkas/hyperliquid issue 209, matching the official UI).
    pub(crate) fn vault_transfer(
        &mut self,
        user: &Address,
        vault: &Address,
        is_deposit: bool,
        amount: Decimal,
        fx: &mut Vec<Effect>,
    ) -> CommandOutcome {
        let full = !is_deposit && amount.is_zero();
        if (amount <= Decimal::ZERO && !full) || amount > policy::MAX_MAGNITUDE {
            return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
        }
        let Some(v) = self.vaults.get(vault) else {
            return CommandOutcome::Error(policy::err_vault_not_registered(vault));
        };
        if self.vaults.contains_key(user) {
            return CommandOutcome::Error(policy::ERR_VAULT_ACTION_BY_VAULT.into());
        }
        let equity = self.vault_equity(vault);
        let before = self.challenge_equity(user);
        if is_deposit {
            if !v.allow_deposits && *user != v.leader {
                return CommandOutcome::Error(policy::ERR_VAULT_DEPOSITS_CLOSED.into());
            }
            if amount < policy::VAULT_MIN_DEPOSIT {
                return CommandOutcome::Error(policy::ERR_VAULT_MIN_DEPOSIT.into());
            }
            if v.total_shares > Decimal::ZERO && equity <= Decimal::ZERO {
                return CommandOutcome::Error(policy::ERR_VAULT_NO_EQUITY.into());
            }
            let available = self.accounts.get(user).map_or(Decimal::ZERO, |a| {
                self.totals_in(a, "").cross_transferable()
            });
            if amount > available {
                return CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into());
            }
            let minted = if v.total_shares.is_zero() {
                amount
            } else {
                amount * v.total_shares / equity
            };
            let now = self.now;
            let leader = v.leader.clone();
            if let Some(a) = self.accounts.get_mut(user) {
                *a.cash_mut("") -= amount;
            }
            *self.accounts.entry(vault.clone()).or_default().cash_mut("") += amount;
            let v = self.vaults.get_mut(vault).expect("checked above");
            v.total_shares += minted;
            let h = v
                .holders
                .entry(user.clone())
                .or_insert_with(|| VaultHolding {
                    entry_ms: now,
                    ..VaultHolding::default()
                });
            if h.shares.is_zero() {
                h.entry_ms = now;
            }
            h.shares += minted;
            h.basis += amount;
            h.lockup_until = if *user == leader {
                now
            } else {
                now + policy::VAULT_LOCKUP_MS
            };
        } else {
            let Some(h) = v.holders.get(user).filter(|h| h.shares > Decimal::ZERO) else {
                return CommandOutcome::Error(policy::ERR_VAULT_NO_SHARES.into());
            };
            if self.now < h.lockup_until {
                return CommandOutcome::Error(policy::ERR_VAULT_LOCKED.into());
            }
            if equity <= Decimal::ZERO {
                return CommandOutcome::Error(policy::ERR_VAULT_NO_EQUITY.into());
            }
            let value = share_value(h.shares, v.total_shares, equity);
            let is_leader = *user == v.leader;
            let rate = if is_leader {
                Decimal::ZERO
            } else {
                commission_rate(value, h.basis)
            };
            // Gross value taken from the holder: the payout plus the leader's profit share.
            let (gross, amount) = if full {
                (value, value * (Decimal::ONE - rate))
            } else {
                (amount / (Decimal::ONE - rate), amount)
            };
            if gross > value {
                return CommandOutcome::Error(policy::ERR_VAULT_WITHDRAW_TOO_MUCH.into());
            }
            if is_leader {
                let left = value - gross;
                let rest = equity - gross;
                if rest > Decimal::ZERO && left < policy::VAULT_LEADER_MIN_FRACTION * rest {
                    return CommandOutcome::Error(policy::ERR_VAULT_LEADER_FLOOR.into());
                }
            }
            let total_shares = v.total_shares;
            let leader = v.leader.clone();
            // The vault's open orders are canceled to free margin ("vaultWithdrawalCanceled:
            // Vaults only. Canceled due to a user's withdrawal from vault", info-endpoint docs).
            if amount > self.vault_releasable(vault) {
                let oids: Vec<Oid> = self
                    .accounts
                    .get(vault)
                    .map(|a| a.open_orders.iter().copied().collect())
                    .unwrap_or_default();
                for oid in oids {
                    self.finish(oid, OrderStatus::VaultWithdrawalCanceled, fx);
                }
            }
            if amount > self.vault_releasable(vault) {
                return CommandOutcome::Error(policy::ERR_VAULT_NOT_RELEASABLE.into());
            }
            let commission = gross - amount;
            let per_share = equity / total_shares;
            let burned = gross / per_share;
            let to_leader = commission / per_share;
            let v = self.vaults.get_mut(vault).expect("checked above");
            let h = v.holders.get_mut(user).expect("checked above");
            let fraction = (gross / value).min(Decimal::ONE);
            let basis_out = h.basis * fraction;
            // A full withdrawal burns exactly what is held.
            let burned = if full { h.shares } else { burned };
            h.shares = (h.shares - burned).max(Decimal::ZERO);
            h.basis -= basis_out;
            h.realized += amount - basis_out;
            h.last_withdrawal = amount;
            v.total_shares -= burned - to_leader;
            if to_leader > Decimal::ZERO {
                let now = self.now;
                let l = v.holders.entry(leader).or_insert_with(|| VaultHolding {
                    entry_ms: now,
                    lockup_until: now,
                    ..VaultHolding::default()
                });
                // The profit share is the leader's income, not money paid in.
                l.shares += to_leader;
                l.realized -= commission;
                l.basis += commission;
            }
            if let Some(a) = self.accounts.get_mut(vault) {
                *a.cash_mut("") -= amount;
            }
            *self.accounts.entry(user.clone()).or_default().cash_mut("") += amount;
        }
        self.after_flow(user, before);
        CommandOutcome::Default
    }

    /// `vaultModify` by the leader.
    pub(crate) fn vault_modify(
        &mut self,
        leader: &Address,
        vault: &Address,
        allow_deposits: Option<bool>,
        always_close_on_withdraw: Option<bool>,
    ) -> CommandOutcome {
        match self.vaults.get_mut(vault) {
            None => CommandOutcome::Error(policy::err_vault_not_registered(vault)),
            Some(v) if v.leader != *leader => {
                CommandOutcome::Error(policy::ERR_VAULT_ONLY_LEADER.into())
            }
            Some(v) => {
                if let Some(a) = allow_deposits {
                    v.allow_deposits = a;
                }
                if let Some(a) = always_close_on_withdraw {
                    v.always_close_on_withdraw = a;
                }
                CommandOutcome::Default
            }
        }
    }

    /// `vaultDistribute` by the leader: pay `amount` out of the vault to every holder in
    /// proportion to their shares (no profit share is taken).
    pub(crate) fn vault_distribute(
        &mut self,
        leader: &Address,
        vault: &Address,
        amount: Decimal,
    ) -> CommandOutcome {
        let Some(v) = self.vaults.get(vault) else {
            return CommandOutcome::Error(policy::err_vault_not_registered(vault));
        };
        if v.leader != *leader {
            return CommandOutcome::Error(policy::ERR_VAULT_ONLY_LEADER.into());
        }
        if amount <= Decimal::ZERO || amount > policy::MAX_MAGNITUDE {
            return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
        }
        let equity = self.vault_equity(vault);
        if equity <= Decimal::ZERO || v.total_shares.is_zero() {
            return CommandOutcome::Error(policy::ERR_VAULT_NO_EQUITY.into());
        }
        if amount > self.vault_releasable(vault).min(equity) {
            return CommandOutcome::Error(policy::ERR_VAULT_NOT_RELEASABLE.into());
        }
        let keep = Decimal::ONE - amount / equity;
        let total = v.total_shares;
        let mut payouts: Vec<(Address, Decimal)> = Vec::new();
        let v = self.vaults.get_mut(vault).expect("checked above");
        for (user, h) in v
            .holders
            .iter_mut()
            .filter(|(_, h)| h.shares > Decimal::ZERO)
        {
            let paid = amount * h.shares / total;
            let basis_out = h.basis * (Decimal::ONE - keep);
            h.shares *= keep;
            h.basis -= basis_out;
            h.realized += paid - basis_out;
            payouts.push((user.clone(), paid));
        }
        v.total_shares *= keep;
        let mut paid_out = Decimal::ZERO;
        for (user, paid) in payouts {
            let before = self.challenge_equity(&user);
            *self.accounts.entry(user.clone()).or_default().cash_mut("") += paid;
            paid_out += paid;
            self.after_flow(&user, before);
        }
        if let Some(a) = self.accounts.get_mut(vault) {
            *a.cash_mut("") -= paid_out;
        }
        CommandOutcome::Default
    }

    /// Vaults trade validator-operated perps only.
    pub(crate) fn check_vault_market(&self, account: &str, coin: &str) -> Result<(), RejectReason> {
        let validator_perp = !coin.starts_with('@')
            && !coin.starts_with('#')
            && !coin.contains('/')
            && crate::engine::coin_dex(coin).is_empty();
        if self.vaults.contains_key(account) && !validator_perp {
            return Err(RejectReason::VaultMarket);
        }
        Ok(())
    }

    /// A vault flow is a deposit or withdrawal for challenge accounting.
    fn after_flow(&mut self, address: &str, before: Option<Decimal>) {
        if let (Some(b), Some(a)) = (before, self.challenge_equity(address)) {
            self.challenge_deposit(address, a - b);
        }
    }
}

/// `shares / total × equity`, zero when nothing is outstanding.
fn share_value(shares: Decimal, total: Decimal, equity: Decimal) -> Decimal {
    if total.is_zero() {
        Decimal::ZERO
    } else {
        shares * equity / total
    }
}

/// The leader's cut of each dollar withdrawn: 10% of the profit part of the holder's value.
fn commission_rate(value: Decimal, basis: Decimal) -> Decimal {
    if value <= Decimal::ZERO || value <= basis {
        return Decimal::ZERO;
    }
    policy::VAULT_LEADER_COMMISSION * (value - basis) / value
}
