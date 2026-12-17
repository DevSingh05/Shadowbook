//! Session capital: each account's opening value and the money that moved in or out since,
//! so PnL is the change in value that trading made. Derived from inputs and successful results
//! so old recordings work without a checkpoint format change.
//!
//! Three ledgers are kept, one per value they are measured against:
//!
//! - **first** ([`SessionCapital::get`]): the first perp dex's account value. Deposits,
//!   `usdClassTransfer` and `sendAsset` in or out of the first dex, sub-account transfers of
//!   first-dex USDC and every vault move are flows.
//! - **perp** ([`SessionCapital::perp`]): every perp dex together ([`Engine::perp_value`]).
//!   Moves between two perp dexes are not flows; moves to or from spot, vaults and
//!   sub-accounts are.
//! - **total** ([`SessionCapital::total`]): perps, spot and vault shares
//!   ([`Engine::total_value`]). `usdClassTransfer`, `sendAsset` to oneself and vault deposits
//!   and withdrawals are moves inside the account; deposits, sub-account transfers (spot tokens
//!   at their USDC price) and, for the vault account itself, what its holders put in or take
//!   out are flows.
//!
//! Funding, fees, liquidations and outcome settlement are none of these: they change the value
//! and so the PnL, exactly once.
//!
//! The ledger also counts each account's traded volume the way mainnet's `portfolio` does
//! ([`SessionCapital::volume`]): every fill, taker or maker, at `px × sz` rounded down to the cent.
use crate::Input;
use rust_decimal::Decimal;
use sb_engine::{Command, CommandOutcome, Effect, Engine, Pool, TokenRef};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// One account since session start or its last reset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Capital {
    /// Opening equity, including any carried positions marked at session start.
    pub start: Decimal,
    /// Subsequent deposits and transfers into this clearinghouse, less transfers out.
    pub net: Decimal,
}

impl Capital {
    /// Change in equity attributable to trading.
    pub fn pnl(self, equity: Decimal) -> Decimal {
        equity - self.start - self.net
    }
}

/// The three ledgers of one account.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
struct Ledgers {
    first: Capital,
    perp: Capital,
    total: Capital,
    /// Volume of every fill and of the perp fills.
    vlm: (Decimal, Decimal),
}

impl Ledgers {
    fn opened(start: Decimal) -> Self {
        let c = Capital {
            start,
            net: Decimal::ZERO,
        };
        Self {
            first: c,
            perp: c,
            total: c,
            vlm: Default::default(),
        }
    }

    fn add(&mut self, d: Delta) {
        self.first.net += d.first;
        self.perp.net += d.perp;
        self.total.net += d.total;
    }
}

/// A flow into one account, per ledger.
#[derive(Debug, Default, Clone, Copy)]
struct Delta {
    first: Decimal,
    perp: Decimal,
    total: Decimal,
}

impl Delta {
    fn all(x: Decimal) -> Self {
        Self {
            first: x,
            perp: x,
            total: x,
        }
    }

    /// USDC of the first dex that leaves the account's perps but stays its own (a vault).
    fn kept(x: Decimal) -> Self {
        Self {
            first: x,
            perp: x,
            total: Decimal::ZERO,
        }
    }

    fn neg(self) -> Self {
        Self {
            first: -self.first,
            perp: -self.perp,
            total: -self.total,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum Flow {
    Open(Decimal),
    Fund(Decimal),
    /// A move between the account's own balances.
    Move {
        from: Pool,
        to: Pool,
        amount: Decimal,
    },
    /// `amount` of `token` in `pool` from the account to its sub-account `sub` (negative: back).
    ToSubAccount {
        sub: String,
        pool: Pool,
        token: String,
        amount: Decimal,
    },
    /// USDC of the first perp dex from the account into the vault `vault` (negative: out). A
    /// vault withdrawal pays exactly the amount asked for.
    ToVault {
        vault: String,
        amount: Decimal,
    },
    /// A full vault withdrawal (`usd: 0`): the amount is known once it ran.
    WithdrawAll {
        vault: String,
    },
    /// `vaultDistribute`: `amount` leaves the vault to its holders by share.
    Distribute {
        vault: String,
        amount: Decimal,
    },
}

/// The same observer runs in the live server and while walking a recording. It serializes so
/// the server can keep it in its snapshot (`portfolio` and the leaderboard then carry across a
/// restart); recordings and their checkpoints never hold it.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct SessionCapital {
    accounts: BTreeMap<String, Ledgers>,
    pending: BTreeMap<u64, (String, Flow)>,
}

impl SessionCapital {
    /// Start at the opening checkpoint, before the first price update.
    pub fn new(engine: &Engine) -> Self {
        let mut ledger = Self::default();
        for a in engine.account_addresses() {
            let at = |v: Decimal| Capital {
                start: v,
                net: Decimal::ZERO,
            };
            ledger.accounts.insert(
                a.to_owned(),
                Ledgers {
                    first: at(engine.clearinghouse_state(a).margin_summary.account_value),
                    perp: at(engine.perp_value(a)),
                    total: at(engine.total_value(a)),
                    vlm: Default::default(),
                },
            );
        }
        ledger
    }

    /// Opening balance and net flows of the first perp dex at the current step.
    pub fn get(&self, address: &str) -> Capital {
        self.accounts
            .get(address)
            .map(|l| l.first)
            .unwrap_or_default()
    }

    /// Opening value and net flows of every perp dex together ([`Engine::perp_value`]).
    pub fn perp(&self, address: &str) -> Capital {
        self.accounts
            .get(address)
            .map(|l| l.perp)
            .unwrap_or_default()
    }

    /// Opening value and net flows of the whole account ([`Engine::total_value`]).
    pub fn total(&self, address: &str) -> Capital {
        self.accounts
            .get(address)
            .map(|l| l.total)
            .unwrap_or_default()
    }

    /// The highest request id with a flow still waiting for its result.
    pub fn max_pending_request_id(&self) -> Option<u64> {
        self.pending.keys().next_back().copied()
    }

    /// Volume traded since the ledger started (the server keeps it across restarts in its
    /// snapshot) or the account was reset: `(every fill, perp fills)`, each fill's `px × sz`
    /// rounded down to the cent, taker and maker alike.
    pub fn volume(&self, address: &str) -> (Decimal, Decimal) {
        self.accounts
            .get(address)
            .map(|l| l.vlm)
            .unwrap_or_default()
    }

    /// Observe one input after application. A queued transfer counts on success,
    /// never when submitted. Reset discards any pending commands for the account.
    pub fn input(&mut self, input: &Input, engine: &Engine) {
        let initial = engine.config().starting_balance;
        match input {
            Input::ResetAccount { address, balance } => {
                self.pending.retain(|_, (a, _)| a != address);
                self.accounts
                    .insert(address.clone(), Ledgers::opened(balance.unwrap_or(initial)));
            }
            Input::MoveAccount { from, to }
                if !engine.has_account(from) && engine.has_account(to) =>
            {
                if let Some(entry) = self.accounts.remove(from) {
                    self.accounts.insert(to.clone(), entry);
                }
                for (a, _) in self.pending.values_mut() {
                    if a == from {
                        a.clone_from(to);
                    }
                }
            }
            Input::Execute(s) | Input::Submit(s) => {
                let flow = match &s.command {
                    Command::CreateAccount { balance } => Flow::Open(balance.unwrap_or(initial)),
                    Command::Fund { amount } => Flow::Fund(*amount),
                    Command::Transfer {
                        from, to, amount, ..
                    } => Flow::Move {
                        from: from.clone(),
                        to: to.clone(),
                        amount: *amount,
                    },
                    Command::SubAccountTransfer {
                        sub,
                        is_deposit,
                        pool,
                        token: TokenRef { name, .. },
                        amount,
                    } => Flow::ToSubAccount {
                        sub: sub.clone(),
                        pool: pool.clone(),
                        token: name.clone(),
                        amount: if *is_deposit { *amount } else { -*amount },
                    },
                    Command::VaultTransfer {
                        vault,
                        is_deposit: false,
                        amount,
                    } if amount.is_zero() => Flow::WithdrawAll {
                        vault: vault.clone(),
                    },
                    Command::VaultTransfer {
                        vault,
                        is_deposit,
                        amount,
                    } => Flow::ToVault {
                        vault: vault.clone(),
                        amount: if *is_deposit { *amount } else { -*amount },
                    },
                    Command::CreateVault { vault, initial, .. } => Flow::ToVault {
                        vault: vault.clone(),
                        amount: *initial,
                    },
                    Command::VaultDistribute { vault, amount } => Flow::Distribute {
                        vault: vault.clone(),
                        amount: *amount,
                    },
                    _ => return,
                };
                self.pending.insert(s.request_id, (s.account.clone(), flow));
            }
            _ => {}
        }
    }

    /// Observe the effects in execution order. Returns whether a new sample is needed.
    pub fn results(&mut self, effects: &[Effect], engine: &Engine) -> bool {
        let mut changed = false;
        for effect in effects {
            if let Effect::Fill { account, fill } = effect {
                let v = sb_engine::portfolio::fill_vlm(fill.px * fill.sz);
                let entry = self
                    .accounts
                    .entry(account.clone())
                    .or_insert_with(|| Ledgers::opened(engine.config().starting_balance));
                entry.vlm.0 += v;
                if !engine.is_spot(&fill.coin) {
                    entry.vlm.1 += v;
                }
                continue;
            }
            let Effect::CommandResult {
                request_id,
                account,
                outcome,
                ..
            } = effect
            else {
                continue;
            };
            let flow = self.pending.remove(request_id).map(|(_, f)| f);
            if !engine.has_account(account) {
                continue;
            }
            let ok = matches!(outcome, CommandOutcome::Default);
            if !self.accounts.contains_key(account) {
                changed = true;
                let start = match flow {
                    Some(Flow::Open(balance)) => balance,
                    Some(Flow::Fund(_)) if ok => Decimal::ZERO,
                    _ => engine.config().starting_balance,
                };
                self.accounts
                    .insert(account.clone(), Ledgers::opened(start));
            }
            if !ok {
                continue;
            }
            // Flows into the account itself and into the other account involved.
            let (mine, other): (Delta, Option<(String, Delta)>) = match flow {
                Some(Flow::Fund(amount)) => (Delta::all(amount), None),
                Some(Flow::Move { from, to, amount }) => {
                    let first = |p: &Pool| matches!(p, Pool::Perp(d) if d.is_empty());
                    let perp = |p: &Pool| matches!(p, Pool::Perp(_));
                    let side = |inside: bool| if inside { amount } else { Decimal::ZERO };
                    let d = Delta {
                        first: side(first(&to)) - side(first(&from)),
                        perp: side(perp(&to)) - side(perp(&from)),
                        total: Decimal::ZERO,
                    };
                    (d, None)
                }
                Some(Flow::ToSubAccount {
                    sub,
                    pool,
                    token,
                    amount,
                }) => {
                    let d = match &pool {
                        Pool::Perp(dex) => Delta {
                            first: if dex.is_empty() {
                                amount
                            } else {
                                Decimal::ZERO
                            },
                            perp: amount,
                            total: amount,
                        },
                        // A spot token counts at its USDC price when it moves.
                        Pool::Spot => Delta {
                            first: Decimal::ZERO,
                            perp: Decimal::ZERO,
                            total: amount * engine.token_px(&token).unwrap_or_default(),
                        },
                    };
                    (d.neg(), Some((sub, d)))
                }
                Some(Flow::ToVault { vault, amount }) => {
                    (Delta::kept(-amount), Some((vault, Delta::all(amount))))
                }
                Some(Flow::WithdrawAll { vault }) => {
                    let paid = engine
                        .vault(&vault)
                        .and_then(|v| v.holders.get(account))
                        .map_or(Decimal::ZERO, |h| h.last_withdrawal);
                    (Delta::kept(paid), Some((vault, Delta::all(-paid))))
                }
                Some(Flow::Distribute { vault, amount }) => {
                    // Every holder's shares shrank by the same factor, so the proportions
                    // after the payout are the ones it was paid by. A holder's USDC rises as
                    // its vault equity falls: a flow for its perps, none for its whole value.
                    if let Some(v) = engine.vault(&vault).filter(|v| !v.total_shares.is_zero()) {
                        for (holder, h) in &v.holders {
                            let paid = amount * h.shares / v.total_shares;
                            self.accounts
                                .entry(holder.clone())
                                .or_default()
                                .add(Delta::kept(paid));
                        }
                    }
                    self.accounts
                        .entry(vault)
                        .or_default()
                        .add(Delta::all(-amount));
                    changed = true;
                    continue;
                }
                Some(Flow::Open(_)) | None => continue,
            };
            if let Some(entry) = self.accounts.get_mut(account) {
                entry.add(mine);
            }
            if let Some((to, d)) = other {
                // A sub-account or vault opens empty, so it starts at zero.
                self.accounts.entry(to).or_default().add(d);
            }
            changed = true;
        }
        changed
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rust_decimal_macros::dec;
    use sb_engine::{EngineConfig, Submission, TokenRef};

    const A: &str = "0x00000000000000000000000000000000000000aa";
    const S: &str = "0x00000000000000000000000000000000000000c1";

    #[test]
    fn vault_creation_deposits_withdrawals_and_distributions_are_flows() {
        const B: &str = "0x00000000000000000000000000000000000000bb";
        let mut engine = Engine::new(EngineConfig::default());
        let mut capital = SessionCapital::new(&engine);
        let steps = [
            (
                A,
                Command::CreateAccount {
                    balance: Some(dec!(1000)),
                },
            ),
            (
                B,
                Command::CreateAccount {
                    balance: Some(dec!(1000)),
                },
            ),
            (
                A,
                Command::CreateVault {
                    vault: S.into(),
                    name: "vault".into(),
                    description: "a paper vault".into(),
                    initial: dec!(400),
                },
            ),
            (
                B,
                Command::VaultTransfer {
                    vault: S.into(),
                    is_deposit: true,
                    amount: dec!(600),
                },
            ),
            (
                A,
                Command::VaultDistribute {
                    vault: S.into(),
                    amount: dec!(100),
                },
            ),
            (
                A,
                Command::VaultTransfer {
                    vault: S.into(),
                    is_deposit: false,
                    amount: dec!(50),
                },
            ),
            // B takes everything it has left.
            (
                B,
                Command::VaultTransfer {
                    vault: S.into(),
                    is_deposit: false,
                    amount: Decimal::ZERO,
                },
            ),
        ];
        for (i, (account, command)) in steps.into_iter().enumerate() {
            if i == 6 {
                // Past B's one-day lockup.
                let clock = Input::Event(sb_core::MarketEvent::Clock {
                    time_ms: 86_400_001,
                });
                clock.apply(&mut engine);
            }
            let input = Input::Execute(Submission {
                request_id: i as u64 + 1,
                account: account.into(),
                apply_at: 0,
                command,
                tx_hash: None,
            });
            let (_, fx) = input.apply(&mut engine);
            assert!(
                fx.iter().any(|e| matches!(
                    e,
                    Effect::CommandResult {
                        outcome: CommandOutcome::Default,
                        ..
                    }
                )),
                "step {i}: {fx:?}"
            );
            capital.input(&input, &engine);
            capital.results(&fx, &engine);
        }
        let equity = |x: &str| engine.clearinghouse_state(x).margin_summary.account_value;
        // Nothing traded: every account's PnL is zero, the vault's included.
        for x in [A, B, S] {
            assert_eq!(capital.get(x).pnl(equity(x)), Decimal::ZERO, "{x}");
        }
        // A: -400 in, +40 distributed, +50 out. B: -600 in, +60 distributed, then its whole
        // remaining 540 out (no profit, so no leader's share).
        assert_eq!(capital.get(A).net, dec!(-310));
        assert_eq!(capital.get(B).net, dec!(0));
        assert_eq!(capital.get(S).net, dec!(310));
    }

    #[test]
    fn a_sub_account_transfer_is_a_flow_on_both_sides() {
        let mut engine = Engine::new(EngineConfig::default());
        let mut capital = SessionCapital::new(&engine);
        let commands = [
            Command::CreateAccount {
                balance: Some(dec!(1000)),
            },
            Command::CreateSubAccount {
                sub: S.into(),
                name: "a".into(),
            },
            Command::SubAccountTransfer {
                sub: S.into(),
                is_deposit: true,
                pool: Pool::Perp(String::new()),
                token: TokenRef {
                    name: "USDC".into(),
                    index: 0,
                },
                amount: dec!(300),
            },
            Command::SubAccountTransfer {
                sub: S.into(),
                is_deposit: false,
                pool: Pool::Perp(String::new()),
                token: TokenRef {
                    name: "USDC".into(),
                    index: 0,
                },
                amount: dec!(100),
            },
        ];
        for (i, command) in commands.into_iter().enumerate() {
            let input = Input::Execute(Submission {
                request_id: i as u64 + 1,
                account: A.into(),
                apply_at: 0,
                command,
                tx_hash: None,
            });
            let (_, fx) = input.apply(&mut engine);
            capital.input(&input, &engine);
            capital.results(&fx, &engine);
        }
        let a = capital.get(A);
        let s = capital.get(S);
        assert_eq!((a.start, a.net), (dec!(1000), dec!(-200)));
        assert_eq!((s.start, s.net), (dec!(0), dec!(200)));
        let equity = |x: &str| engine.clearinghouse_state(x).margin_summary.account_value;
        assert_eq!(a.pnl(equity(A)), Decimal::ZERO);
        assert_eq!(s.pnl(equity(S)), Decimal::ZERO);
    }
}
