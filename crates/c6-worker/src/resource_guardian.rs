//! Deterministic forecasts and ownership-separated reclamation plans.
//! Planning never authorizes deletion of an agent's or an external directory.

use std::collections::BTreeMap;

use c6_api::machines::{MachineBuildFolder, MachineSample};

use crate::build_leases::Config;

#[derive(Default)]
pub(crate) struct Guardian {
    previous: Option<MachineSample>,
    previous_folders: Option<(i64, u64)>,
    noticed: std::collections::BTreeSet<String>,
}

#[derive(Default, Debug)]
pub(crate) struct Forecast {
    pub warning: bool,
    pub critical: bool,
}

fn projected(available: u64, prior: u64, elapsed_ms: i64, horizon_secs: u64) -> u64 {
    if elapsed_ms <= 0 {
        return available;
    }
    let growth = prior.saturating_sub(available) as u128 * u128::from(horizon_secs) * 1000 / elapsed_ms as u128;
    available.saturating_sub(growth.min(u128::from(u64::MAX)) as u64)
}

impl Guardian {
    pub(crate) fn sample(&mut self, sample: &MachineSample, config: &Config) -> Forecast {
        let mut forecast = Forecast::default();
        for disk in sample.disks.iter().filter(|d| d.total > 0) {
            let predicted = self
                .previous
                .as_ref()
                .and_then(|old| {
                    old.disks
                        .iter()
                        .find(|d| d.mount == disk.mount)
                        .map(|d| projected(disk.available, d.available, sample.at_ms.saturating_sub(old.at_ms), config.forecast_secs))
                })
                .unwrap_or(disk.available);
            forecast.warning |= predicted < config.warning_bytes || (predicted as f64) < disk.total as f64 * config.warning_percent / 100.0;
            // Forecasts warn, but observed critical pressure holds admission.
            forecast.critical |= (disk.available as f64) < disk.total as f64 * config.critical_percent / 100.0;
        }
        let predicted_memory = self
            .previous
            .as_ref()
            .map(|old| {
                projected(sample.memory_available, old.memory_available, sample.at_ms.saturating_sub(old.at_ms), config.forecast_secs)
            })
            .unwrap_or(sample.memory_available);
        if sample.memory_total > 0 {
            forecast.warning |= predicted_memory < config.memory_reserve;
            forecast.critical |= sample.memory_available < config.memory_reserve;
        }
        self.previous = Some(sample.clone());
        if !forecast.warning && !forecast.critical {
            self.noticed.clear();
        }
        forecast
    }

    pub(crate) fn needs_notice(&self, session: &str) -> bool {
        !self.noticed.contains(session)
    }

    pub(crate) fn noticed(&mut self, session: &str) {
        self.noticed.insert(session.into());
    }

    /// Independent folder growth can warn sooner than a noisy partition
    /// sample (other processes may free space while build folders grow).
    pub(crate) fn folders(&mut self, now: i64, folders: &[MachineBuildFolder], available: Option<u64>, config: &Config) -> bool {
        let bytes = folders.iter().fold(0u64, |sum, folder| sum.saturating_add(folder.bytes));
        let warning = available.is_some_and(|available| {
            self.previous_folders.is_some_and(|(then, prior)| {
                let growth = bytes.saturating_sub(prior);
                projected(available, available.saturating_add(growth), now.saturating_sub(then), config.forecast_secs)
                    < config.warning_bytes
            })
        });
        self.previous_folders = available.map(|_| (now, bytes));
        warning
    }
}

#[derive(Default, Debug)]
pub(crate) struct ReclaimPlan {
    pub sessions: BTreeMap<String, Vec<MachineBuildFolder>>,
    pub orphans: Vec<MachineBuildFolder>,
    pub foreign: Vec<MachineBuildFolder>,
}

pub(crate) fn plan(folders: &[MachineBuildFolder]) -> ReclaimPlan {
    let mut result = ReclaimPlan::default();
    for folder in folders {
        if !folder.session_ids.is_empty() && folder.archived_at_ms.is_none() {
            for session in &folder.session_ids {
                result.sessions.entry(session.clone()).or_default().push(folder.clone());
            }
        } else if folder.carbon6_owned && !folder.active && !folder.partial {
            result.orphans.push(folder.clone());
        } else {
            result.foreign.push(folder.clone());
        }
    }
    for folders in result.sessions.values_mut() {
        folders.sort_by_key(|f| (f.last_used_ms.unwrap_or(i64::MIN), std::cmp::Reverse(f.bytes)));
    }
    result
}

pub(crate) fn listing(folders: &[MachineBuildFolder]) -> String {
    folders
        .iter()
        .take(64)
        .map(|f| {
            // JSON quoting keeps paths from becoming instructions/Markdown syntax.
            format!(
                "- {}: {} bytes; last used {} ms; active {}; partial {}",
                serde_json::to_string(&f.path).unwrap_or_default(),
                f.bytes,
                f.last_used_ms.map_or_else(|| "unknown".into(), |ms| ms.to_string()),
                f.active,
                f.partial
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use c6_api::machines::MachineDisk;

    #[test]
    fn reclaim_plan_never_leaks_another_sessions_folders_or_deletes_foreign_output() {
        let owned = |path: &str, session: &str| MachineBuildFolder {
            path: path.into(),
            session_ids: vec![session.into()],
            bytes: 10,
            ..Default::default()
        };
        let orphan = MachineBuildFolder { path: "/managed/old".into(), carbon6_owned: true, ..Default::default() };
        let foreign = MachineBuildFolder { path: "/external/output".into(), ..Default::default() };
        let plan = plan(&[owned("/one/output", "one"), owned("/two/output", "two"), orphan, foreign]);
        assert_eq!(plan.sessions["one"].len(), 1);
        assert_eq!(plan.sessions["one"][0].path, "/one/output");
        assert_eq!(plan.sessions["two"][0].path, "/two/output");
        assert_eq!(plan.orphans[0].path, "/managed/old");
        assert_eq!(plan.foreign[0].path, "/external/output");
    }

    #[test]
    fn archived_owners_are_not_woken_for_reclamation() {
        let archived = MachineBuildFolder {
            path: "/managed/old-output".into(),
            session_ids: vec!["archived-owner".into()],
            archived_at_ms: Some(1000),
            carbon6_owned: true,
            ..Default::default()
        };
        let plan = plan(&[archived]);
        assert!(plan.sessions.is_empty());
        assert_eq!(plan.orphans.len(), 1);
    }

    #[test]
    fn eligible_orphans_use_the_existing_cleanup_policy_and_foreign_folders_become_cards() {
        let orphan = MachineBuildFolder {
            path: "/managed/old-output".into(),
            bytes: 10,
            carbon6_owned: true,
            archived_at_ms: Some(1000),
            last_used_ms: Some(1000),
            ..Default::default()
        };
        let foreign = MachineBuildFolder { path: "/external/output".into(), bytes: 20, ..Default::default() };
        let reclaim = plan(&[orphan, foreign]);
        let eligible = crate::machines::build_folders::plan(
            &reclaim.orphans,
            &crate::machines::build_folders::CleanupRequest::Archived,
            5000,
            std::time::Duration::from_secs(1),
        );
        let mut deleted = Vec::new();
        let cleaned = crate::machines::build_folders::cleanup_with(
            &eligible,
            true,
            |_| false,
            |path| {
                deleted.push(path.to_owned());
                Ok(())
            },
        );
        assert_eq!(cleaned.bytes, 10);
        assert_eq!(deleted, [std::path::PathBuf::from("/managed/old-output")]);
        assert_eq!(reclaim.foreign.len(), 1);
        assert_eq!(reclaim.foreign[0].path, "/external/output");
    }

    #[test]
    fn reclaim_notices_are_once_per_session_per_pressure_episode() {
        let mut guardian = Guardian::default();
        assert!(guardian.needs_notice("one"));
        guardian.noticed("one");
        assert!(!guardian.needs_notice("one"));
        assert!(guardian.needs_notice("two"));
        let config = Config { warning_bytes: 0, memory_reserve: 0, ..Default::default() };
        guardian.sample(&MachineSample::default(), &config);
        assert!(guardian.needs_notice("one"));
    }

    #[test]
    fn unknown_disk_headroom_does_not_trigger_a_zero_space_growth_forecast() {
        let mut guardian = Guardian::default();
        let config = Config { warning_bytes: 100, forecast_secs: 10, ..Default::default() };
        let folders = |bytes| vec![MachineBuildFolder { bytes, ..Default::default() }];
        assert!(!guardian.folders(1000, &folders(100), Some(1000), &config));
        assert!(!guardian.folders(2000, &folders(500), None, &config));
        assert!(!guardian.folders(3000, &folders(900), None, &config));
        assert!(!guardian.folders(4000, &folders(1300), Some(1000), &config), "returning telemetry starts a measured baseline");
        assert!(guardian.folders(5000, &folders(1700), Some(1000), &config), "known headroom still forecasts growth");
    }

    #[test]
    fn forecast_warns_before_critical_and_recovers_with_injected_sample_times() {
        let mut guardian = Guardian::default();
        let config = Config { warning_bytes: 0, memory_reserve: 0, forecast_secs: 10, ..Default::default() };
        let sample = |at_ms, available| MachineSample {
            at_ms,
            disks: vec![MachineDisk { mount: "/".into(), total: 1000, available, ..Default::default() }],
            ..Default::default()
        };
        assert!(!guardian.sample(&sample(1000, 400), &config).warning);
        let forecast = guardian.sample(&sample(11000, 250), &config);
        assert!(forecast.warning);
        assert!(!forecast.critical);
        assert!(guardian.sample(&sample(21000, 40), &config).critical);
        assert!(!guardian.sample(&sample(31000, 500), &config).critical);
    }
}
