//! Hook trigger definitions: session and context events that deliver a
//! prompt without a time schedule. A trigger is a crossing or an event,
//! never a continuously true condition.

use std::fmt;

/// The default re-arm band below a context threshold, in percentage points.
pub const DEFAULT_CONTEXT_HYSTERESIS: u8 = 5;
/// The shortest idle interval a trigger may request.
pub const MIN_TRIGGER_INTERVAL_MS: u64 = 10_000;
/// The shared context-trigger delivery cooldown: at most one prompt per
/// session per minute across context-threshold and compaction triggers.
pub const CONTEXT_TRIGGER_COOLDOWN_MS: u64 = 60_000;

/// One session or context event a hook can observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookTrigger {
    /// The first worker bind for a brand-new session.
    SessionStart,
    /// A worker bind that opened an existing session.
    SessionResume,
    /// A settled turn with no attached client for at least this long.
    Idle { interval_ms: u64 },
    /// Context usage crossed this percentage from below the hysteresis band.
    Context { threshold: u8, hysteresis: u8 },
    /// One compaction attempt settled.
    CompactionSettled,
}

impl HookTrigger {
    /// Parse the stored trigger form (`session:start`, `idle:5m`,
    /// `context:75`, `context:75:10`, `compaction:settled`).
    ///
    /// # Errors
    ///
    /// Returns an error for an unknown event, an interval shorter than
    /// [`MIN_TRIGGER_INTERVAL_MS`], or a threshold outside 1-100.
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let text = text.trim();
        match text {
            "session:start" => return Ok(Self::SessionStart),
            "session:resume" => return Ok(Self::SessionResume),
            "compaction:settled" => return Ok(Self::CompactionSettled),
            _ => {}
        }
        if let Some(rest) = text.strip_prefix("idle:") {
            let interval_ms = parse_trigger_duration(rest).ok_or_else(|| {
                anyhow::anyhow!("Invalid idle trigger. Use: idle:<duration> (for example idle:5m)")
            })?;
            if interval_ms < MIN_TRIGGER_INTERVAL_MS {
                anyhow::bail!("Idle trigger interval must be at least 10 seconds");
            }
            return Ok(Self::Idle { interval_ms });
        }
        if let Some(rest) = text.strip_prefix("context:") {
            let mut parts = rest.split(':');
            let threshold = parts
                .next()
                .and_then(|value| value.trim().parse::<u8>().ok())
                .filter(|value| (1..=100).contains(value))
                .ok_or_else(|| {
                    anyhow::anyhow!("Invalid context trigger. Use: context:<1-100>[:<band>]")
                })?;
            let hysteresis = match parts.next() {
                Some(value) => value
                    .trim()
                    .parse::<u8>()
                    .ok()
                    .filter(|value| *value <= 50 && *value < threshold)
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "Context trigger band must be 0-50 and smaller than the threshold"
                        )
                    })?,
                None => DEFAULT_CONTEXT_HYSTERESIS.min(threshold - 1),
            };
            if parts.next().is_some() {
                anyhow::bail!("Invalid context trigger. Use: context:<1-100>[:<band>]");
            }
            return Ok(Self::Context {
                threshold,
                hysteresis,
            });
        }
        anyhow::bail!(
            "Unknown hook trigger. Use session:start, session:resume, idle:<duration>, context:<1-100>, or compaction:settled"
        )
    }

    /// The canonical stored form.
    #[must_use]
    pub fn canonical(&self) -> String {
        match self {
            Self::SessionStart => "session:start".to_string(),
            Self::SessionResume => "session:resume".to_string(),
            Self::Idle { interval_ms } => format!("idle:{}", format_trigger_duration(*interval_ms)),
            Self::Context {
                threshold,
                hysteresis,
            } => {
                if *hysteresis == DEFAULT_CONTEXT_HYSTERESIS {
                    format!("context:{threshold}")
                } else {
                    format!("context:{threshold}:{hysteresis}")
                }
            }
            Self::CompactionSettled => "compaction:settled".to_string(),
        }
    }

    /// Whether this trigger shares the context-trigger delivery cooldown.
    #[must_use]
    pub fn is_context(&self) -> bool {
        matches!(self, Self::Context { .. } | Self::CompactionSettled)
    }

    /// Whether this trigger is observed at a worker bind (`start`/`resume`).
    #[must_use]
    pub fn is_session(&self) -> bool {
        matches!(self, Self::SessionStart | Self::SessionResume)
    }
}

impl fmt::Display for HookTrigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical())
    }
}

/// What one context sample means for an armed context trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextTriggerAction {
    /// No crossing and no re-arm.
    None,
    /// Usage fell into the hysteresis band: the trigger is armed again.
    Rearm,
    /// Usage crossed the threshold while armed: deliver and disarm.
    Fire,
}

/// Decide one context sample. `percent` is the live context usage.
#[must_use]
pub fn context_trigger_action(
    percent: f64,
    threshold: u8,
    hysteresis: u8,
    armed: bool,
) -> ContextTriggerAction {
    let below_band = if hysteresis == 0 {
        percent < f64::from(threshold)
    } else {
        percent <= f64::from(threshold.saturating_sub(hysteresis))
    };
    if below_band {
        return if armed {
            ContextTriggerAction::None
        } else {
            ContextTriggerAction::Rearm
        };
    }
    if percent >= f64::from(threshold) && armed {
        ContextTriggerAction::Fire
    } else {
        ContextTriggerAction::None
    }
}

/// Whether an idle trigger is due: the session has been quiet for the whole
/// interval since the later of the turn activity and its last fire.
#[must_use]
pub fn idle_trigger_due(
    now: u64,
    last_activity: u64,
    last_run_at: Option<u64>,
    interval_ms: u64,
) -> bool {
    if last_activity == 0 && last_run_at.is_none() {
        return false;
    }
    let since = last_activity.max(last_run_at.unwrap_or(0));
    now.saturating_sub(since) >= interval_ms
}

fn parse_trigger_duration(rest: &str) -> Option<u64> {
    let (amount, unit) = super::split_amount_unit(rest)?;
    let multiplier = super::unit_multiplier(unit, true)?;
    amount.checked_mul(multiplier)
}

fn format_trigger_duration(millis: u64) -> String {
    let seconds = millis / 1000;
    if millis.is_multiple_of(3_600_000) {
        format!("{}h", millis / 3_600_000)
    } else if millis.is_multiple_of(60_000) {
        format!("{}m", millis / 60_000)
    } else {
        format!("{seconds}s")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trigger_forms_round_trip() {
        for text in [
            "session:start",
            "session:resume",
            "idle:10s",
            "idle:5m",
            "idle:2h",
            "context:75",
            "context:90:10",
            "compaction:settled",
        ] {
            let trigger = HookTrigger::parse(text).unwrap();
            assert_eq!(trigger.canonical(), text);
        }
        assert_eq!(
            HookTrigger::parse("idle:300s").unwrap().canonical(),
            "idle:5m"
        );
    }

    #[test]
    fn trigger_forms_reject_bad_values() {
        for text in [
            "",
            "session:end",
            "idle:5s",
            "idle:",
            "context:0",
            "context:101",
            "context:75:75",
            "context:75:0:1",
        ] {
            assert!(HookTrigger::parse(text).is_err(), "{text}");
        }
    }

    #[test]
    fn context_hysteresis_fires_once_and_rearms_below_the_band() {
        assert_eq!(
            context_trigger_action(74.0, 75, 5, true),
            ContextTriggerAction::None
        );
        assert_eq!(
            context_trigger_action(75.0, 75, 5, true),
            ContextTriggerAction::Fire
        );
        // Above the threshold and disarmed: no second fire.
        assert_eq!(
            context_trigger_action(90.0, 75, 5, false),
            ContextTriggerAction::None
        );
        // Inside the band is not enough to re-arm.
        assert_eq!(
            context_trigger_action(70.0, 75, 5, false),
            ContextTriggerAction::Rearm
        );
        assert_eq!(
            context_trigger_action(69.0, 75, 5, false),
            ContextTriggerAction::Rearm
        );
        assert_eq!(
            context_trigger_action(60.0, 75, 5, false),
            ContextTriggerAction::Rearm
        );
        assert_eq!(
            context_trigger_action(75.0, 75, 5, true),
            ContextTriggerAction::Fire
        );
        // A zero band re-arms only below the threshold, never at it.
        assert_eq!(
            context_trigger_action(75.0, 75, 0, false),
            ContextTriggerAction::None
        );
        assert_eq!(
            context_trigger_action(74.9, 75, 0, false),
            ContextTriggerAction::Rearm
        );
    }

    #[test]
    fn idle_waits_for_the_later_of_activity_and_its_last_fire() {
        assert!(!idle_trigger_due(100_000, 0, None, 10_000));
        assert!(!idle_trigger_due(10_000, 1_000, None, 10_000));
        assert!(idle_trigger_due(11_000, 1_000, None, 10_000));
        assert!(!idle_trigger_due(15_000, 1_000, Some(10_000), 10_000));
        assert!(idle_trigger_due(20_000, 1_000, Some(10_000), 10_000));
        assert!(!idle_trigger_due(20_000, 19_000, None, 10_000));
    }
}
