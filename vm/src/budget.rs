//! Budget scopes and resource accounting (IR v3, SPEC §8).
//!
//! Every fiber carries the meters of the budget scopes it runs in, outermost
//! first: the run's own meter (workflow budget with step/retry/token/cost
//! limits), one meter per enclosing `budget(..) { }` scope, and one
//! accumulator per open checkpoint body of a durable run. A spawned fiber
//! inherits its parent's meters; `BudgetSpawn` adds a new scope meter for the
//! scope's fiber. Usage (steps, tool calls, retries, tokens, cost) is charged
//! to every meter of the fiber that caused it, so an inner scope can only
//! narrow what the outer ones allow: whichever limit is crossed first fails
//! its scope, and the scope's fibers are cancelled.
//!
//! All quantities are integers: cost is counted in micro-units (1 USD =
//! 1_000_000), so accounting is exact and identical on every backend.

use std::cell::Cell;
use std::time::Instant;

use serde_json::{json, Value as J};
use zal_ir::{Budget, BUDGET_ERRORS};

/// Resources used by a run, a scope or a checkpoint body.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// Calls, started tasks, and taken backward jumps (loop iterations).
    pub steps: u64,
    pub tool_calls: u64,
    /// Repeated `retry` attempts (the first attempt is not a retry).
    pub retries: u64,
    /// Tokens reported by host calls.
    pub tokens: u64,
    /// Cost reported by host calls, in micro-units.
    pub cost_micros: u64,
    /// Bytes allocated by data-sized operations (ZAL 0.5, `max_alloc_bytes`);
    /// only charged in runs and scopes that set that limit.
    pub alloc_bytes: u64,
}

impl Usage {
    pub fn add(&mut self, o: &Usage) {
        self.steps = self.steps.saturating_add(o.steps);
        self.tool_calls = self.tool_calls.saturating_add(o.tool_calls);
        self.retries = self.retries.saturating_add(o.retries);
        self.tokens = self.tokens.saturating_add(o.tokens);
        self.cost_micros = self.cost_micros.saturating_add(o.cost_micros);
        self.alloc_bytes = self.alloc_bytes.saturating_add(o.alloc_bytes);
    }

    pub fn is_zero(&self) -> bool {
        *self == Usage::default()
    }

    pub fn to_json(&self) -> J {
        let mut j = json!({ "steps": self.steps, "tool_calls": self.tool_calls, "retries": self.retries, "tokens": self.tokens, "cost_micros": self.cost_micros });
        // Absent unless charged, so journals of unmetered runs keep their 0.4 shape.
        if self.alloc_bytes > 0 {
            j["alloc_bytes"] = json!(self.alloc_bytes);
        }
        j
    }

    /// Parse usage written by `to_json` or reported by a host (`tokens` and
    /// `cost_micros`); missing fields are 0, anything but a non-negative
    /// integer is an error (fail closed: a host must not undo spending).
    pub fn from_json(j: &J) -> Result<Usage, String> {
        let o = j.as_object().ok_or("usage must be an object")?;
        let mut u = Usage::default();
        for (k, v) in o {
            let n = v.as_u64().ok_or_else(|| format!("usage `{k}` must be a non-negative integer"))?;
            match k.as_str() {
                "steps" => u.steps = n,
                "tool_calls" => u.tool_calls = n,
                "retries" => u.retries = n,
                "tokens" => u.tokens = n,
                "cost_micros" => u.cost_micros = n,
                "alloc_bytes" => u.alloc_bytes = n,
                _ => return Err(format!("unknown usage field `{k}` (tokens, cost_micros)")),
            }
        }
        Ok(u)
    }
}

/// What happens when a meter's limit is crossed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MeterKind {
    /// The run's workflow budget: the run traps.
    Run,
    /// A `budget(..)` scope whose body runs in this fiber: the scope fails
    /// with `Err(BudgetError.X)` and its fibers are cancelled.
    Scope(u32),
    /// Usage of an open checkpoint body (journaled with its result); no limits.
    Ckpt,
}

pub(crate) struct Meter {
    pub(crate) limits: Budget,
    /// Pre-unwrapped limits (`u64::MAX` when unset): `used > limit` is
    /// identical to `max.is_some_and(|m| used > m)` for every `u64`.
    max_steps: u64,
    max_alloc: u64,
    steps: Cell<u64>,
    tool_calls: Cell<u64>,
    retries: Cell<u64>,
    tokens: Cell<u64>,
    cost_micros: Cell<u64>,
    alloc_bytes: Cell<u64>,
    /// `BudgetError` tag of the limit that failed the scope.
    pub(crate) failed: Cell<Option<u16>>,
    pub(crate) kind: MeterKind,
    pub(crate) deadline: Option<Instant>,
    /// Host calls in flight that were started inside this scope (only
    /// counted when the scope sets `max_parallel`).
    pub(crate) inflight: Cell<u32>,
}

impl Meter {
    pub(crate) fn new(kind: MeterKind, limits: Budget, deadline: Option<Instant>) -> Meter {
        let max_steps = limits.max_steps.unwrap_or(u64::MAX);
        let max_alloc = limits.max_alloc_bytes.unwrap_or(u64::MAX);
        Meter {
            limits,
            max_steps,
            max_alloc,
            steps: Cell::new(0),
            tool_calls: Cell::new(0),
            retries: Cell::new(0),
            tokens: Cell::new(0),
            cost_micros: Cell::new(0),
            alloc_bytes: Cell::new(0),
            failed: Cell::new(None),
            kind,
            deadline,
            inflight: Cell::new(0),
        }
    }

    pub(crate) fn usage(&self) -> Usage {
        Usage {
            steps: self.steps.get(),
            tool_calls: self.tool_calls.get(),
            retries: self.retries.get(),
            tokens: self.tokens.get(),
            cost_micros: self.cost_micros.get(),
            alloc_bytes: self.alloc_bytes.get(),
        }
    }

    #[cfg(test)]
    pub(crate) fn set_usage(&self, u: Usage) {
        self.steps.set(u.steps);
        self.tool_calls.set(u.tool_calls);
        self.retries.set(u.retries);
        self.tokens.set(u.tokens);
        self.cost_micros.set(u.cost_micros);
        self.alloc_bytes.set(u.alloc_bytes);
    }

    #[inline(always)]
    pub(crate) fn add_alloc(&self, bytes: u64) -> bool {
        let next = self.alloc_bytes.get().saturating_add(bytes);
        self.alloc_bytes.set(next);
        (next > self.max_alloc) | self.failed.get().is_some()
    }

    #[inline(always)]
    pub(crate) fn add_steps(&self, n: u64) -> bool {
        let next = self.steps.get().saturating_add(n);
        self.steps.set(next);
        (next > self.max_steps) | self.failed.get().is_some()
    }

    pub(crate) fn add_usage(&self, u: &Usage) {
        self.steps.set(self.steps.get().saturating_add(u.steps));
        self.tool_calls.set(self.tool_calls.get().saturating_add(u.tool_calls));
        self.retries.set(self.retries.get().saturating_add(u.retries));
        self.tokens.set(self.tokens.get().saturating_add(u.tokens));
        self.cost_micros.set(self.cost_micros.get().saturating_add(u.cost_micros));
        self.alloc_bytes.set(self.alloc_bytes.get().saturating_add(u.alloc_bytes));
    }

    /// The first limit the usage is over, as a `BudgetError` tag.
    pub(crate) fn exceeded(&self) -> Option<u16> {
        let l = &self.limits;
        let over = |used: u64, max: Option<u64>| max.is_some_and(|m| used > m);
        if self.steps.get() > self.max_steps {
            Some(1)
        } else if self.kind != MeterKind::Run && over(self.tool_calls.get(), l.max_tool_calls) {
            Some(2)
        } else if over(self.retries.get(), l.max_retries) {
            Some(3)
        } else if over(self.tokens.get(), l.max_tokens) {
            Some(4)
        } else if over(self.cost_micros.get(), l.max_cost_micros) {
            Some(5)
        } else if self.alloc_bytes.get() > self.max_alloc {
            Some(6)
        } else {
            None
        }
    }
}

/// Name of a `BudgetError` variant.
pub fn error_name(tag: u16) -> &'static str {
    BUDGET_ERRORS.get(tag as usize).copied().unwrap_or("Unknown")
}

/// Trap text of a run-level limit, in the style of the 0.1 budget traps.
pub(crate) fn describe(tag: u16, l: &Budget) -> String {
    let n = |x: Option<u64>| x.unwrap_or(0);
    match tag {
        1 => format!("more than {} steps", n(l.max_steps)),
        2 => format!("more than {} tool calls", n(l.max_tool_calls)),
        3 => format!("more than {} retries", n(l.max_retries)),
        4 => format!("more than {} tokens", n(l.max_tokens)),
        5 => format!("cost above {} micro-units", n(l.max_cost_micros)),
        6 => format!("more than {} allocated bytes", n(l.max_alloc_bytes)),
        _ => format!("timeout of {} ms", l.timeout_ms.unwrap_or(0)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_json_round_trip_and_validation() {
        let u = Usage { steps: 3, tool_calls: 2, retries: 1, tokens: 900, cost_micros: 12_500, alloc_bytes: 0 };
        assert_eq!(Usage::from_json(&u.to_json()).unwrap(), u);
        assert!(u.to_json().get("alloc_bytes").is_none());
        let m = Usage { alloc_bytes: 4096, ..u };
        assert_eq!(Usage::from_json(&m.to_json()).unwrap(), m);
        assert_eq!(Usage::from_json(&json!({"tokens": 5})).unwrap(), Usage { tokens: 5, ..Usage::default() });
        assert!(Usage::from_json(&json!({"tokens": -1})).is_err());
        assert!(Usage::from_json(&json!({"tokens": 1.5})).is_err());
        assert!(Usage::from_json(&json!({"credits": 1})).is_err());
        assert!(Usage::from_json(&json!(7)).is_err());
    }

    #[test]
    fn usage_saturates() {
        let mut u = Usage { tokens: u64::MAX - 1, ..Usage::default() };
        u.add(&Usage { tokens: 10, ..Usage::default() });
        assert_eq!(u.tokens, u64::MAX);
    }

    #[test]
    fn first_crossed_limit_wins_and_equal_is_allowed() {
        let m = Meter::new(MeterKind::Scope(0), Budget { max_tokens: Some(10), max_cost_micros: Some(5), ..Budget::default() }, None);
        m.set_usage(Usage { tokens: 10, cost_micros: 5, ..Usage::default() });
        assert_eq!(m.exceeded(), None);
        m.set_usage(Usage { tokens: 11, cost_micros: 6, ..Usage::default() });
        assert_eq!(m.exceeded().map(error_name), Some("Tokens"));
    }

    #[test]
    fn alloc_limit_maps_to_memory() {
        let m = Meter::new(MeterKind::Scope(0), Budget { max_alloc_bytes: Some(100), ..Budget::default() }, None);
        m.set_usage(Usage { alloc_bytes: 100, ..Usage::default() });
        assert_eq!(m.exceeded(), None);
        m.set_usage(Usage { alloc_bytes: 101, ..Usage::default() });
        assert_eq!(m.exceeded().map(error_name), Some("Memory"));
        assert_eq!(describe(6, &m.limits), "more than 100 allocated bytes");
    }
}
