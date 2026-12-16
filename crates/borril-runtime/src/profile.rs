use borril_kernel::{Limit, TemplateSpec};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::str::FromStr;

/// The set of defaults and checks a runtime runs under.
///
/// A profile is always chosen explicitly, by `borrild --profile`, `BORRIL_PROFILE`, the config
/// file, [`RuntimeBuilder::profile`](crate::RuntimeBuilder::profile) or the Python SDK, and is
/// never detected from the environment.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Profile {
    /// Lenient limits and no startup checks, for working on an agent.
    #[default]
    Development,
    /// Tight limits, durable storage, JSON logs and startup checks that fail fast.
    Production,
}

impl Profile {
    /// Returns the profile's name as written in flags and the config file.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Development => "development",
            Self::Production => "production",
        }
    }
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Profile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "development" => Ok(Self::Development),
            "production" => Ok(Self::Production),
            other => Err(format!(
                "unknown profile '{other}'; expected 'development' or 'production'"
            )),
        }
    }
}

/// One of the limits the profiles set defaults for.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum LimitName {
    /// Model calls one turn may make before it is told to answer.
    StepsPerTurn,
    /// Spend one turn may make, across its whole subagent tree.
    TurnSpend,
    /// Spend one user, an instance key across all agents, may make in a rolling 24 hours.
    DailySpend,
    /// How deep subagents may nest.
    SubagentDepth,
    /// Subagents that may run at once under one root instance.
    ConcurrentSubagents,
    /// Model calls one turn's whole subagent tree may make.
    TurnModelCalls,
}

impl LimitName {
    /// Every limit, in the order the defaults table lists them.
    pub const ALL: [LimitName; 6] = [
        Self::StepsPerTurn,
        Self::TurnSpend,
        Self::DailySpend,
        Self::SubagentDepth,
        Self::ConcurrentSubagents,
        Self::TurnModelCalls,
    ];

    /// Returns the key the config file, `borrild` flags (with dashes) and `borril doctor` use.
    pub fn key(self) -> &'static str {
        match self {
            Self::StepsPerTurn => "max_steps_per_turn",
            Self::TurnSpend => "max_turn_spend_usd",
            Self::DailySpend => "daily_spend_per_user_usd",
            Self::SubagentDepth => "max_subagent_depth",
            Self::ConcurrentSubagents => "max_concurrent_subagents",
            Self::TurnModelCalls => "max_turn_model_calls",
        }
    }

    /// Returns the limit whose config key is `key`.
    pub fn from_key(key: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|n| n.key() == key)
    }

    /// Returns whether the limit is an amount of money, written in dollars and kept in
    /// micro-dollars.
    pub fn is_money(self) -> bool {
        matches!(self, Self::TurnSpend | Self::DailySpend)
    }

    fn max_value(self) -> u64 {
        match self {
            Self::SubagentDepth => 8,
            Self::ConcurrentSubagents => u64::from(u32::MAX),
            Self::StepsPerTurn | Self::TurnModelCalls => u64::from(u32::MAX) - 1,
            Self::TurnSpend | Self::DailySpend => u64::MAX - 1,
        }
    }

    fn min_value(self) -> u64 {
        match self {
            Self::SubagentDepth | Self::TurnSpend | Self::DailySpend => 0,
            Self::StepsPerTurn | Self::ConcurrentSubagents | Self::TurnModelCalls => 1,
        }
    }

    /// Checks that `limit` is a value this limit accepts.
    ///
    /// # Errors
    ///
    /// Returns a message naming the key when the value is out of range.
    pub fn check(self, limit: Limit<u64>) -> Result<(), String> {
        match limit {
            Limit::At(v) if v < self.min_value() || v > self.max_value() => Err(format!(
                "{} must be between {} and {}, got {}",
                self.key(),
                self.render(Limit::At(self.min_value())),
                self.render(Limit::At(self.max_value())),
                self.render(limit)
            )),
            Limit::Unlimited if self == Self::ConcurrentSubagents => Err(format!(
                "{} must be a number; 'unlimited' is not allowed",
                self.key()
            )),
            _ => Ok(()),
        }
    }

    /// Renders a value of this limit for people, with dollars for money.
    pub fn render(self, limit: Limit<u64>) -> String {
        match limit {
            Limit::Unset if self == Self::TurnModelCalls => "2 × steps per turn".into(),
            Limit::Unset => "unset".into(),
            Limit::Unlimited => "unlimited".into(),
            Limit::At(v) if self.is_money() => format_usd(v),
            Limit::At(v) => v.to_string(),
        }
    }
}

const fn usd(dollars: u64) -> Limit<u64> {
    Limit::At(dollars * 1_000_000)
}

/// The built-in defaults of both profiles, side by side: each row is a limit, its
/// `development` default, then its `production` default.
///
/// A model-call row left unset derives its value from the steps per turn, two calls per step
/// and at least four, across the turn's subagent tree.
pub const DEFAULT_LIMITS: [(LimitName, Limit<u64>, Limit<u64>); 6] = [
    (LimitName::StepsPerTurn, Limit::Unlimited, Limit::At(50)),
    (LimitName::TurnSpend, usd(15), usd(3)),
    (LimitName::DailySpend, Limit::Unlimited, usd(5)),
    (LimitName::SubagentDepth, Limit::At(3), Limit::At(3)),
    (LimitName::ConcurrentSubagents, Limit::At(8), Limit::At(3)),
    (LimitName::TurnModelCalls, Limit::Unset, Limit::At(100)),
];

/// Where an effective limit came from, lowest precedence first.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LimitSource {
    /// The built-in table for the active profile.
    BuiltIn,
    /// The config file.
    ConfigFile,
    /// A `borrild` flag or a [`RuntimeBuilder`](crate::RuntimeBuilder) setting.
    Flag,
    /// The agent's own setting.
    Agent,
    /// The host's override for one user.
    Host,
}

impl fmt::Display for LimitSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BuiltIn => "built-in",
            Self::ConfigFile => "config file",
            Self::Flag => "flag",
            Self::Agent => "agent",
            Self::Host => "host",
        })
    }
}

/// Limits set at one level of precedence, such as a config file section or a set of flags.
///
/// Every entry starts unset, which leaves the level below in place.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LimitOverrides {
    entries: Vec<(LimitName, Limit<u64>)>,
}

impl LimitOverrides {
    /// Sets one limit, replacing an earlier value for it.
    ///
    /// # Errors
    ///
    /// Returns a message when the value is out of range for the limit.
    pub fn set(&mut self, name: LimitName, limit: Limit<u64>) -> Result<(), String> {
        name.check(limit)?;
        self.entries.retain(|(n, _)| *n != name);
        if !limit.is_unset() {
            self.entries.push((name, limit));
        }
        Ok(())
    }

    /// Returns the limit set for `name`, or unset.
    pub fn get(&self, name: LimitName) -> Limit<u64> {
        self.entries
            .iter()
            .find(|(n, _)| *n == name)
            .map_or(Limit::Unset, |(_, l)| *l)
    }

    /// Parses a value as written in a flag: a number, dollars for money, or `unlimited`.
    ///
    /// # Errors
    ///
    /// Returns a message naming the key when the value doesn't parse or is out of range.
    pub fn parse_value(name: LimitName, raw: &str) -> Result<Limit<u64>, String> {
        let raw = raw.trim();
        let limit = if raw == "unlimited" {
            Limit::Unlimited
        } else if name.is_money() {
            let dollars: f64 = raw.parse().map_err(|_| {
                format!(
                    "{} takes dollars, such as 2.50, or 'unlimited'; got '{raw}'",
                    name.key()
                )
            })?;
            Limit::At(usd_to_micro(dollars).map_err(|e| format!("{}: {e}", name.key()))?)
        } else {
            Limit::At(raw.parse::<u64>().map_err(|_| {
                format!(
                    "{} takes a whole number or 'unlimited'; got '{raw}'",
                    name.key()
                )
            })?)
        };
        name.check(limit)?;
        Ok(limit)
    }
}

/// Converts dollars to micro-dollars.
///
/// # Errors
///
/// Returns a message when the amount is negative or not finite.
pub fn usd_to_micro(dollars: f64) -> Result<u64, String> {
    if !dollars.is_finite() || dollars < 0.0 {
        return Err(format!(
            "an amount must be a non-negative number of dollars, got {dollars}"
        ));
    }
    Ok((dollars * 1_000_000.0).round() as u64)
}

/// Formats micro-dollars as dollars, such as `$3` or `$0.25`.
pub fn format_usd(micro: u64) -> String {
    let dollars = micro / 1_000_000;
    let cents_rest = micro % 1_000_000;
    if cents_rest == 0 {
        format!("${dollars}")
    } else {
        let frac = format!("{cents_rest:06}");
        let frac = frac.trim_end_matches('0');
        let frac = if frac.len() < 2 {
            format!("{frac:0<2}")
        } else {
            frac.to_string()
        };
        format!("${dollars}.{frac}")
    }
}

/// The limits a runtime runs under: the active profile's table, then the config file, then
/// flags, each with where it came from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EffectiveLimits {
    profile: Profile,
    entries: Vec<(LimitName, Limit<u64>, LimitSource)>,
}

impl EffectiveLimits {
    /// Returns the built-in defaults of `profile`.
    pub fn for_profile(profile: Profile) -> Self {
        Self {
            profile,
            entries: DEFAULT_LIMITS
                .iter()
                .map(|(name, dev, prod)| {
                    let value = match profile {
                        Profile::Development => *dev,
                        Profile::Production => *prod,
                    };
                    (*name, value, LimitSource::BuiltIn)
                })
                .collect(),
        }
    }

    /// Returns the active profile.
    pub fn profile(&self) -> Profile {
        self.profile
    }

    /// Layers `overrides` over these limits, recording `source` for each limit they set.
    pub fn apply(&mut self, overrides: &LimitOverrides, source: LimitSource) {
        for (name, value, src) in &mut self.entries {
            let o = overrides.get(*name);
            if !o.is_unset() {
                *value = o;
                *src = source.clone();
            }
        }
    }

    /// Returns a limit's effective value.
    pub fn get(&self, name: LimitName) -> Limit<u64> {
        self.entry(name).0
    }

    /// Returns a limit's effective value and where it came from.
    pub fn entry(&self, name: LimitName) -> (Limit<u64>, LimitSource) {
        self.entries
            .iter()
            .find(|(n, _, _)| *n == name)
            .map_or((Limit::Unset, LimitSource::BuiltIn), |(_, l, s)| {
                (*l, s.clone())
            })
    }

    /// Returns every limit with its value and source, in table order.
    pub fn entries(&self) -> Vec<(LimitName, Limit<u64>, LimitSource)> {
        self.entries.clone()
    }

    /// Returns the concurrent subagent cap per root instance.
    pub fn concurrent_subagents(&self) -> usize {
        self.get(LimitName::ConcurrentSubagents)
            .value()
            .map_or(usize::MAX, |v| usize::try_from(v).unwrap_or(usize::MAX))
            .max(1)
    }

    /// Fills every limit `template` leaves unset from these limits. Limits the template sets
    /// are kept, because an agent's own setting always wins.
    pub fn resolve_template(&self, template: &mut TemplateSpec) {
        let budget = &mut template.budget_policy;
        budget.max_steps_per_turn = budget
            .max_steps_per_turn
            .or(narrow(self.get(LimitName::StepsPerTurn)));
        budget.max_turn_spend_microdollars = budget
            .max_turn_spend_microdollars
            .or(self.get(LimitName::TurnSpend));
        budget.max_turn_model_calls = budget
            .max_turn_model_calls
            .or(narrow(self.get(LimitName::TurnModelCalls)));
        template.max_subagent_depth = template
            .max_subagent_depth
            .or(narrow(self.get(LimitName::SubagentDepth)));
    }

    /// Returns where each of a registered template's limits came from: the agent when it set
    /// the limit itself, otherwise the source of the runtime's value.
    pub fn template_sources(&self, own: &TemplateSpec) -> Vec<(LimitName, LimitSource)> {
        let agent_set = |name: LimitName| match name {
            LimitName::StepsPerTurn => !own.budget_policy.max_steps_per_turn.is_unset(),
            LimitName::TurnSpend => !own.budget_policy.max_turn_spend_microdollars.is_unset(),
            LimitName::TurnModelCalls => !own.budget_policy.max_turn_model_calls.is_unset(),
            LimitName::SubagentDepth => !own.max_subagent_depth.is_unset(),
            LimitName::DailySpend | LimitName::ConcurrentSubagents => false,
        };
        LimitName::ALL
            .into_iter()
            .map(|n| {
                if agent_set(n) {
                    (n, LimitSource::Agent)
                } else {
                    (n, self.entry(n).1)
                }
            })
            .collect()
    }
}

impl Default for EffectiveLimits {
    fn default() -> Self {
        Self::for_profile(Profile::Development)
    }
}

fn narrow<T: borril_kernel::LimitValue>(limit: Limit<u64>) -> Limit<T> {
    match limit {
        Limit::Unset => Limit::Unset,
        Limit::Unlimited => Limit::Unlimited,
        Limit::At(v) => T::from_u64(v).map_or(Limit::Unlimited, Limit::At),
    }
}

/// Returns the model calls a turn's subagent tree may make under `template`: its own setting,
/// or two per step and at least four when it leaves the row derived.
pub fn turn_model_calls(template: &TemplateSpec) -> usize {
    match template.budget_policy.max_turn_model_calls {
        Limit::At(v) => v as usize,
        Limit::Unlimited => usize::MAX,
        Limit::Unset => (template.budget_policy.max_steps_per_turn.value_or_max() as usize)
            .saturating_mul(2)
            .max(4),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn production_table_and_overrides_resolve_with_sources() {
        let mut limits = EffectiveLimits::for_profile(Profile::Production);
        assert_eq!(limits.get(LimitName::StepsPerTurn), Limit::At(50));
        assert_eq!(limits.get(LimitName::TurnSpend), Limit::At(3_000_000));
        let mut file = LimitOverrides::default();
        file.set(LimitName::StepsPerTurn, Limit::At(40)).unwrap();
        limits.apply(&file, LimitSource::ConfigFile);
        let mut flags = LimitOverrides::default();
        flags
            .set(
                LimitName::DailySpend,
                LimitOverrides::parse_value(LimitName::DailySpend, "unlimited").unwrap(),
            )
            .unwrap();
        limits.apply(&flags, LimitSource::Flag);
        assert_eq!(
            limits.entry(LimitName::StepsPerTurn),
            (Limit::At(40), LimitSource::ConfigFile)
        );
        assert_eq!(
            limits.entry(LimitName::DailySpend),
            (Limit::Unlimited, LimitSource::Flag)
        );
        assert!(LimitOverrides::parse_value(LimitName::StepsPerTurn, "0").is_err());
        assert!(LimitOverrides::parse_value(LimitName::ConcurrentSubagents, "unlimited").is_err());
        assert_eq!(
            LimitOverrides::parse_value(LimitName::TurnSpend, "2.5").unwrap(),
            Limit::At(2_500_000)
        );
        assert_eq!(format_usd(2_500_000), "$2.50");
        assert_eq!(format_usd(15_000_000), "$15");
        assert_eq!(format_usd(1_234), "$0.001234");
    }
}
