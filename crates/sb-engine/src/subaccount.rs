//! Sub-accounts (`createSubAccount`, `subAccountTransfer`, `subAccountSpotTransfer`).
//!
//! A sub-account is an ordinary paper account with no key of its own: its master signs for it by
//! putting the sub-account's address in the request's `vaultAddress` (the server routes that).
//! The engine keeps which master owns which sub-account and moves balances between the two.
//! Addresses are chosen by the caller ([`Command::CreateSubAccount`] carries one), so the engine
//! stays free of hashing and a replay creates the very same addresses.

use rust_decimal::Decimal;
use serde::{Deserialize, Serialize};

use crate::engine::{Account, Engine};
use crate::policy;
use crate::types::{CommandOutcome, Pool, TokenRef};
use sb_core::Address;

/// What the engine records about one sub-account.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubAccountLink {
    /// The account that created it and signs for it.
    pub master: Address,
    /// Its name, unique among the master's sub-accounts.
    pub name: String,
    /// Creation order among all sub-accounts (from 0), for listing them in the order made.
    pub index: u64,
}

impl Engine {
    /// The master of `address` when it is a sub-account.
    pub fn sub_account_master(&self, address: &str) -> Option<&str> {
        self.sub_accounts.get(address).map(|l| l.master.as_str())
    }

    /// The sub-accounts of `master` in creation order: `(address, link)`.
    pub fn sub_accounts_of(&self, master: &str) -> Vec<(&str, &SubAccountLink)> {
        let mut subs: Vec<(&str, &SubAccountLink)> = self
            .sub_accounts
            .iter()
            .filter(|(_, l)| l.master == master)
            .map(|(a, l)| (a.as_str(), l))
            .collect();
        subs.sort_by_key(|(_, l)| l.index);
        subs
    }

    /// `createSubAccount` for `master`: open `sub` empty and link it.
    pub(crate) fn create_sub_account(
        &mut self,
        master: &Address,
        sub: Address,
        name: String,
    ) -> CommandOutcome {
        if self.sub_accounts.contains_key(master) {
            return CommandOutcome::Error(policy::ERR_SUB_ACCOUNT_OF_SUB_ACCOUNT.into());
        }
        let volume = self
            .accounts
            .get(master)
            .map_or(Decimal::ZERO, |a| a.cum_vlm);
        if volume < self.config.sub_account_min_volume {
            return CommandOutcome::Error(policy::err_sub_account_volume(
                self.config.sub_account_min_volume,
                volume,
            ));
        }
        if let Err(e) = self.check_sub_account_name(master, &name, None) {
            return e;
        }
        if self.sub_accounts_of(master).len() >= policy::sub_account_allowance(volume) {
            return CommandOutcome::Error(policy::ERR_TOO_MANY_SUB_ACCOUNTS.into());
        }
        if sub == *master || self.accounts.contains_key(&sub) || self.agents.contains_key(&sub) {
            return CommandOutcome::Error(policy::ERR_SUB_ACCOUNT_ADDRESS_TAKEN.into());
        }
        let index = self
            .sub_accounts
            .values()
            .map(|l| l.index + 1)
            .max()
            .unwrap_or(0);
        self.accounts.insert(
            sub.clone(),
            Account {
                abstraction: self.config.new_account_mode,
                ..Account::default()
            },
        );
        self.sub_accounts.insert(
            sub,
            SubAccountLink {
                master: master.clone(),
                name,
                index,
            },
        );
        CommandOutcome::Default
    }

    /// A valid name, free among `master`'s sub-accounts other than `except`.
    fn check_sub_account_name(
        &self,
        master: &str,
        name: &str,
        except: Option<&str>,
    ) -> Result<(), CommandOutcome> {
        if name.is_empty() || name.chars().count() > policy::SUB_ACCOUNT_NAME_MAX_CHARS {
            return Err(CommandOutcome::Error(policy::ERR_SUB_ACCOUNT_NAME.into()));
        }
        let taken = self
            .sub_accounts_of(master)
            .iter()
            .any(|(a, l)| l.name == name && Some(*a) != except);
        if taken {
            return Err(CommandOutcome::Error(
                policy::ERR_SUB_ACCOUNT_NAME_TAKEN.into(),
            ));
        }
        Ok(())
    }

    /// `subAccountModify`: rename `master`'s sub-account `sub`.
    pub(crate) fn rename_sub_account(
        &mut self,
        master: &Address,
        sub: &Address,
        name: String,
    ) -> CommandOutcome {
        if self.sub_account_master(sub) != Some(master.as_str()) {
            return CommandOutcome::Error(policy::err_sub_account_not_registered(sub, master));
        }
        if let Err(e) = self.check_sub_account_name(master, &name, Some(sub)) {
            return e;
        }
        if let Some(l) = self.sub_accounts.get_mut(sub) {
            l.name = name;
        }
        CommandOutcome::Default
    }

    /// `subAccountTransfer` / `subAccountSpotTransfer`: move `amount` of `token` in `pool`
    /// from `master` to its sub-account `sub` (`is_deposit`) or back.
    pub(crate) fn sub_account_transfer(
        &mut self,
        master: &Address,
        sub: &Address,
        is_deposit: bool,
        pool: &Pool,
        token: &TokenRef,
        amount: Decimal,
    ) -> CommandOutcome {
        if self.sub_account_master(sub) != Some(master.as_str()) {
            let (from, to) = if is_deposit {
                (master.as_str(), sub.as_str())
            } else {
                (sub.as_str(), master.as_str())
            };
            return CommandOutcome::Error(policy::err_sub_account_transfer(from, to));
        }
        if amount <= Decimal::ZERO || amount > policy::MAX_MAGNITUDE {
            return CommandOutcome::Error(policy::ERR_INVALID_AMOUNT.into());
        }
        let (from, to) = if is_deposit {
            (master, sub)
        } else {
            (sub, master)
        };
        // A unified account keeps its USDC in the first dex's cross balance; a spot USDC move
        // spends it from there, and what arrives on either side is swept back.
        let spot_usdc = *pool == Pool::Spot && token.index == 0;
        if spot_usdc {
            self.unified_fund_spot(from);
        }
        let before = (self.challenge_equity(from), self.challenge_equity(to));
        let Some(source) = self.accounts.get(from) else {
            return CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into());
        };
        let available = match pool {
            Pool::Perp(dex) => self.totals_in(source, dex).cross_transferable(),
            Pool::Spot => {
                source.spot_total(&token.name) - self.spot_hold(source, &token.name, None)
            }
        };
        let outcome = if amount > available {
            CommandOutcome::Error(policy::ERR_INSUFFICIENT_TRANSFER.into())
        } else {
            for (address, delta) in [(from, -amount), (to, amount)] {
                let acct = self.accounts.entry(address.clone()).or_default();
                match pool {
                    Pool::Perp(dex) => *acct.cash_mut(dex) += delta,
                    Pool::Spot => {
                        let b = acct.spot.entry(token.name.clone()).or_default();
                        b.token = token.index;
                        b.total += delta;
                    }
                }
            }
            CommandOutcome::Default
        };
        if spot_usdc {
            self.unified_sweep(from);
            self.unified_sweep(to);
        }
        if outcome == CommandOutcome::Default {
            for (address, b) in [(from, before.0), (to, before.1)] {
                if let (Some(b), Some(a)) = (b, self.challenge_equity(address)) {
                    self.challenge_deposit(address, a - b);
                }
            }
        }
        outcome
    }
}
