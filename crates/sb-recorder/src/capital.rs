//! Session capital, kept twice: for the default perp clearinghouse, and for the whole account
//! (every perp dex plus spot, as [`Engine::total_equity`] values it). Derived from inputs and
//! successful results so old recordings work without a checkpoint format change.
//!
//! A transfer between the account's own balances (perp to spot, first dex to a builder dex) is a
//! flow for the perp ledger and not for the whole-account one.
use crate::Input;
use rust_decimal::Decimal;
use sb_engine::{Command, CommandOutcome, Effect, Engine, Pool};
use std::collections::BTreeMap;

/// One account since session start or its last reset.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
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

#[derive(Debug)]
enum Flow {
    Open(Decimal),
    Fund(Decimal),
    Deposit(Decimal),
    /// USDC of the first perp dex moved from the account to its sub-account or a vault `sub`
    /// (negative: back from it). A vault withdrawal pays exactly the amount asked for.
    ToSubAccount {
        sub: String,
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

/// Which ledger a flow moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Scope {
    Both,
    /// Between the first perp dex and another balance of the same account.
    PerpOnly,
    /// Between a balance other than the first perp dex and another account.
    TotalOnly,
}

/// The same observer runs in the live server and while walking a recording.
#[derive(Debug, Default)]
pub struct SessionCapital {
    accounts: BTreeMap<String, Capital>,
    totals: BTreeMap<String, Capital>,
    pending: BTreeMap<u64, (String, Flow, Scope)>,
}

impl SessionCapital {
    /// Start at the opening checkpoint, before the first price update.
    pub fn new(engine: &Engine) -> Self {
        let mut ledger = Self::default();
        for a in engine.account_addresses() {
            let start = engine.clearinghouse_state(a).margin_summary.account_value;
            ledger.accounts.insert(
                a.to_owned(),
                Capital {
                    start,
                    net: Decimal::ZERO,
                },
            );
            ledger.totals.insert(
                a.to_owned(),
                Capital {
                    start: engine.total_equity(a).unwrap_or(start),
                    net: Decimal::ZERO,
                },
            );
        }
        ledger
    }

    /// Opening balance and net flows of the default perp clearinghouse at the current step.
    pub fn get(&self, address: &str) -> Capital {
        self.accounts.get(address).copied().unwrap_or_default()
    }

    /// Opening balance and net flows of the whole account (every perp dex and spot); its PnL is
    /// taken against [`Engine::total_equity`].
    pub fn total(&self, address: &str) -> Capital {
        self.totals.get(address).copied().unwrap_or_default()
    }

    /// Observe one input after application. A queued transfer counts on success,
    /// never when submitted. Reset discards any pending commands for the account.
    pub fn input(&mut self, input: &Input, engine: &Engine) {
        let initial = engine.config().starting_balance;
        match input {
            Input::ResetAccount { address, balance } => {
                self.pending.retain(|_, (a, _, _)| a != address);
                for ledger in [&mut self.accounts, &mut self.totals] {
                    ledger.insert(
                        address.clone(),
                        Capital {
                            start: balance.unwrap_or(initial),
                            net: Decimal::ZERO,
                        },
                    );
                }
            }
            Input::MoveAccount { from, to }
                if !engine.has_account(from) && engine.has_account(to) =>
            {
                for ledger in [&mut self.accounts, &mut self.totals] {
                    if let Some(entry) = ledger.remove(from) {
                        ledger.insert(to.clone(), entry);
                    }
                }
                for (a, _, _) in self.pending.values_mut() {
                    if a == from {
                        a.clone_from(to);
                    }
                }
            }
            Input::Execute(s) | Input::Submit(s) => {
                let mut scope = Scope::Both;
                let flow = match &s.command {
                    Command::CreateAccount { balance } => Flow::Open(balance.unwrap_or(initial)),
                    Command::Fund { amount } => Flow::Fund(*amount),
                    Command::Transfer {
                        from: Pool::Perp(d),
                        amount,
                        ..
                    } if d.is_empty() => {
                        scope = Scope::PerpOnly;
                        Flow::Deposit(-*amount)
                    }
                    Command::Transfer {
                        to: Pool::Perp(d),
                        amount,
                        ..
                    } if d.is_empty() => {
                        scope = Scope::PerpOnly;
                        Flow::Deposit(*amount)
                    }
                    Command::SubAccountTransfer {
                        sub,
                        is_deposit,
                        pool: Pool::Perp(d),
                        amount,
                        ..
                    } if d.is_empty() => Flow::ToSubAccount {
                        sub: sub.clone(),
                        amount: if *is_deposit { *amount } else { -*amount },
                    },
                    // USDC moved to or from a sub-account on spot or a builder dex. Other spot
                    // tokens have no fixed USDC value and are left out.
                    Command::SubAccountTransfer {
                        sub,
                        is_deposit,
                        token,
                        amount,
                        ..
                    } if token.name == "USDC" => {
                        scope = Scope::TotalOnly;
                        Flow::ToSubAccount {
                            sub: sub.clone(),
                            amount: if *is_deposit { *amount } else { -*amount },
                        }
                    }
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
                    } => Flow::ToSubAccount {
                        sub: vault.clone(),
                        amount: if *is_deposit { *amount } else { -*amount },
                    },
                    Command::CreateVault { vault, initial, .. } => Flow::ToSubAccount {
                        sub: vault.clone(),
                        amount: *initial,
                    },
                    Command::VaultDistribute { vault, amount } => Flow::Distribute {
                        vault: vault.clone(),
                        amount: *amount,
                    },
                    _ => return,
                };
                self.pending
                    .insert(s.request_id, (s.account.clone(), flow, scope));
            }
            _ => {}
        }
    }

    /// Observe the effects in execution order. Returns whether a new sample is needed.
    pub fn results(&mut self, effects: &[Effect], engine: &Engine) -> bool {
        let mut changed = false;
        for effect in effects {
            let Effect::CommandResult {
                request_id,
                account,
                outcome,
                ..
            } = effect
            else {
                continue;
            };
            let pending = self.pending.remove(request_id).map(|(_, f, s)| (f, s));
            if !engine.has_account(account) {
                continue;
            }
            let ok = matches!(outcome, CommandOutcome::Default);
            let (flow, scope) = match pending {
                Some((f, s)) => (Some(f), s),
                None => (None, Scope::Both),
            };
            for (ledger, applies) in [
                (&mut self.accounts, scope != Scope::TotalOnly),
                (&mut self.totals, scope != Scope::PerpOnly),
            ] {
                changed |= apply(
                    ledger,
                    account,
                    flow.as_ref().filter(|_| applies),
                    flow.as_ref(),
                    ok,
                    engine,
                );
            }
        }
        changed
    }
}

/// One command's result on one ledger: opens the account's entry when it is new (from `opened`,
/// the flow whatever the ledger) and books `flow` when it succeeded.
fn apply(
    ledger: &mut BTreeMap<String, Capital>,
    account: &str,
    flow: Option<&Flow>,
    opened: Option<&Flow>,
    ok: bool,
    engine: &Engine,
) -> bool {
    let mut changed = false;
    let entry = ledger.entry(account.to_string()).or_insert_with(|| {
        changed = true;
        Capital {
            start: match opened {
                Some(Flow::Open(balance)) => *balance,
                Some(Flow::Fund(_)) if ok => Decimal::ZERO,
                _ => engine.config().starting_balance,
            },
            net: Decimal::ZERO,
        }
    });
    match flow {
        Some(Flow::Deposit(delta) | Flow::Fund(delta)) if ok => {
            entry.net += *delta;
            changed = true;
        }
        Some(Flow::ToSubAccount { sub, amount }) if ok => {
            entry.net -= *amount;
            // A sub-account opens empty, so it starts at zero.
            ledger.entry(sub.clone()).or_default().net += *amount;
            changed = true;
        }
        Some(Flow::WithdrawAll { vault }) if ok => {
            let paid = engine
                .vault(vault)
                .and_then(|v| v.holders.get(account))
                .map_or(Decimal::ZERO, |h| h.last_withdrawal);
            entry.net += paid;
            ledger.entry(vault.clone()).or_default().net -= paid;
            changed = true;
        }
        Some(Flow::Distribute { vault, amount }) if ok => {
            // Every holder's shares shrank by the same factor, so the proportions after the
            // payout are the ones it was paid by.
            if let Some(v) = engine.vault(vault).filter(|v| !v.total_shares.is_zero()) {
                for (holder, h) in &v.holders {
                    ledger.entry(holder.clone()).or_default().net +=
                        *amount * h.shares / v.total_shares;
                }
            }
            ledger.entry(vault.clone()).or_default().net -= *amount;
            changed = true;
        }
        _ => {}
    }
    changed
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
