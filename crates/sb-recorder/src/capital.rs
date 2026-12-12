//! Session capital for the default perp clearinghouse. Derived from inputs and
//! successful results so old recordings work without a checkpoint format change.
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
}

/// The same observer runs in the live server and while walking a recording.
#[derive(Debug, Default)]
pub struct SessionCapital {
    accounts: BTreeMap<String, Capital>,
    pending: BTreeMap<u64, (String, Flow)>,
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
        }
        ledger
    }

    /// Opening balance and net flows at the current step.
    pub fn get(&self, address: &str) -> Capital {
        self.accounts.get(address).copied().unwrap_or_default()
    }

    /// Observe one input after application. A queued transfer counts on success,
    /// never when submitted. Reset discards any pending commands for the account.
    pub fn input(&mut self, input: &Input, engine: &Engine) {
        let initial = engine.config().starting_balance;
        match input {
            Input::ResetAccount { address, balance } => {
                self.pending.retain(|_, (a, _)| a != address);
                self.accounts.insert(
                    address.clone(),
                    Capital {
                        start: balance.unwrap_or(initial),
                        net: Decimal::ZERO,
                    },
                );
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
                        from: Pool::Perp(d),
                        amount,
                        ..
                    } if d.is_empty() => Flow::Deposit(-*amount),
                    Command::Transfer {
                        to: Pool::Perp(d),
                        amount,
                        ..
                    } if d.is_empty() => Flow::Deposit(*amount),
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
            let entry = self.accounts.entry(account.clone()).or_insert_with(|| {
                changed = true;
                Capital {
                    start: match flow {
                        Some(Flow::Open(balance)) => balance,
                        Some(Flow::Fund(_)) if matches!(outcome, CommandOutcome::Default) => {
                            Decimal::ZERO
                        }
                        _ => engine.config().starting_balance,
                    },
                    net: Decimal::ZERO,
                }
            });
            if let Some(Flow::Deposit(delta) | Flow::Fund(delta)) = flow
                && matches!(outcome, CommandOutcome::Default)
            {
                entry.net += delta;
                changed = true;
            }
        }
        changed
    }
}
