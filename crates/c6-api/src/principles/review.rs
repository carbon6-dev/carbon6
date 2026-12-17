//! Evidence contracts, not a merge gate. These checks never execute commands,
//! authorize exceptions, or settle an obligation.
use super::{PolicyRule, RuleRef};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Bend {
    pub principle_id: String,
    pub version: i64,
    pub reason: String,
    pub evidence_refs: Vec<String>,
    pub alternative_or_mitigation: String,
    pub exception_needed: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct SelfCheck {
    pub project: String,
    /// A head-owned doc:<id>, with an exact immutable document revision.
    pub artifact_ref: String,
    pub artifact_version: i64,
    pub policy_revision: i64,
    pub policy_digest: String,
    pub principle_versions: Vec<RuleRef>,
    /// Required even when empty: omitted is not the same as no bends.
    pub bends: Vec<Bend>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReviewRequest {
    pub realm: String,
    pub project: String,
    pub work: Option<String>,
    /// Exact candidate commit, never a mutable branch name.
    pub candidate_ref: String,
    pub base_commit: String,
    pub policy_revision: i64,
    pub policy_digest: String,
    pub principle_versions: Vec<RuleRef>,
    pub criteria_refs: Vec<String>,
    pub decision_refs: Vec<String>,
    pub author_session: String,
    pub review_obligation: String,
    /// Rebase is an explicit, recorded capture, not replacement of the old row.
    pub previous_baseline: Option<String>,
    pub reason: String,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReviewBaseline {
    pub id: String,
    pub request: ReviewRequest,
    pub contract: crate::project_contract::ProjectContract,
    /// Exact head-resolved scope inputs at capture, not candidate metadata.
    pub scope_inputs: serde_json::Value,
    /// Full rules and check forms; never prompt-selected or truncated.
    pub rules: Vec<PolicyRule>,
    pub created_at: i64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(rename_all = "snake_case")]
pub enum VerdictOutcome {
    Upheld,
    NotApplicable,
    Violated,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct Verdict {
    pub reference: RuleRef,
    pub outcome: VerdictOutcome,
    pub rationale: String,
    pub evidence_refs: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct ReviewException {
    pub reference: RuleRef,
    pub baseline_id: String,
    pub candidate_ref: String,
    pub base_commit: String,
    pub decision_ref: String,
    pub reason: String,
    pub valid_until: i64,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[cfg_attr(feature = "schema", derive(schemars::JsonSchema))]
#[serde(deny_unknown_fields)]
pub struct IntegrationReceipt {
    pub review_obligation: String,
    pub baseline_id: String,
    pub candidate_ref: String,
    pub reviewer_session: String,
    pub verdicts: Vec<Verdict>,
    pub exceptions: Vec<ReviewException>,
}

fn text(s: &str) -> bool {
    !s.trim().is_empty() && s.len() <= 8000
}

fn refs(xs: &[String], required: bool) -> bool {
    (!required || !xs.is_empty()) && xs.len() <= 64 && xs.iter().all(|s| text(s) && s.len() <= 2000)
}

fn set(xs: &[RuleRef]) -> Option<BTreeSet<(&str, i64)>> {
    let out: BTreeSet<_> = xs.iter().map(|r| (r.id.as_str(), r.version)).collect();
    (out.len() == xs.len() && xs.iter().all(|r| text(&r.id) && r.version > 0)).then_some(out)
}

pub fn exact_versions(expected: &[RuleRef], actual: &[RuleRef]) -> bool {
    set(expected).zip(set(actual)).is_some_and(|(a, b)| a == b)
}

pub fn commit(s: &str) -> bool {
    matches!(s.len(), 40 | 64) && s.bytes().all(|b| b.is_ascii_hexdigit())
}

impl SelfCheck {
    pub fn validate(&self, revision: i64, digest: &str, rules: &[PolicyRule]) -> Result<(), &'static str> {
        let expected: Vec<_> = rules.iter().map(|r| r.reference.clone()).collect();
        if !text(&self.project)
            || !self.artifact_ref.starts_with("doc:")
            || self.artifact_version <= 0
            || self.policy_revision != revision
            || self.policy_digest != digest
            || !exact_versions(&expected, &self.principle_versions)
        {
            return Err("self-check needs the exact artifact and full current policy set");
        }
        let mut seen = BTreeSet::new();
        for b in &self.bends {
            if !expected.iter().any(|r| r.id == b.principle_id && r.version == b.version)
                || !seen.insert((&b.principle_id, b.version))
                || !text(&b.reason)
                || !text(&b.alternative_or_mitigation)
                || !refs(&b.evidence_refs, true)
            {
                return Err("bend needs one applicable version, reason, evidence and mitigation");
            }
        }
        Ok(())
    }
}

impl ReviewBaseline {
    pub fn validate(&self) -> Result<(), &'static str> {
        let r = &self.request;
        let expected: Vec<_> = self.rules.iter().map(|r| r.reference.clone()).collect();
        if !text(&self.id)
            || !text(&r.realm)
            || !text(&r.project)
            || !text(&r.author_session)
            || !text(&r.review_obligation)
            || !commit(&r.candidate_ref)
            || !commit(&r.base_commit)
            || r.policy_revision < 0
            || !text(&r.policy_digest)
            || !exact_versions(&expected, &r.principle_versions)
            || !refs(&r.criteria_refs, false)
            || !refs(&r.decision_refs, false)
            || r.reason.len() > 8000
            || r.previous_baseline.as_ref().is_some_and(|p| !text(p) || !text(&r.reason))
        {
            return Err("baseline needs immutable candidate/base, policy identity and exact rule versions");
        }
        Ok(())
    }

    pub fn validate_rebase(&self, previous: &Self) -> Result<(), &'static str> {
        let a = &self.request;
        let b = &previous.request;
        if a.previous_baseline.as_deref() != Some(&previous.id)
            || !text(&a.reason)
            || a.realm != b.realm
            || a.project != b.project
            || a.work != b.work
            || a.author_session != b.author_session
            || a.review_obligation != b.review_obligation
            || previous.rules.iter().any(|r| r.rule.severity == "blocking" && !self.rules.contains(r))
        {
            return Err("rebase must retain its lineage and blocking rules; resolve policy changes explicitly");
        }
        Ok(())
    }
}

impl IntegrationReceipt {
    /// `approved_exceptions` must come from authenticated human decisions, not
    /// the review payload. This is validation only; no obligation is closed.
    pub fn validate(&self, baseline: &ReviewBaseline, approved_exceptions: &[ReviewException], now: i64) -> Result<(), &'static str> {
        baseline.validate()?;
        let b = &baseline.request;
        if self.baseline_id != baseline.id
            || self.review_obligation != b.review_obligation
            || self.candidate_ref != b.candidate_ref
            || !text(&self.reviewer_session)
            || self.reviewer_session == b.author_session
        {
            return Err("receipt needs the exact baseline, candidate, obligation and independent reviewer");
        }
        let actual: Vec<_> = self.verdicts.iter().map(|v| v.reference.clone()).collect();
        if !exact_versions(&b.principle_versions, &actual)
            || self.verdicts.iter().any(|v| !text(&v.rationale) || !refs(&v.evidence_refs, true))
        {
            return Err("missing, duplicate or invalid verdict evidence");
        }
        let mut seen = BTreeSet::new();
        for e in &self.exceptions {
            if e.baseline_id != baseline.id
                || e.candidate_ref != b.candidate_ref
                || e.base_commit != b.base_commit
                || e.valid_until <= now
                || !text(&e.reason)
                || !text(&e.decision_ref)
                || !seen.insert((&e.reference.id, e.reference.version))
                || !approved_exceptions.contains(e)
                || !self.verdicts.iter().any(|v| v.reference == e.reference && v.outcome == VerdictOutcome::Violated)
            {
                return Err("exception needs an exact authorized decision and unchanged validity bounds");
            }
        }
        Ok(())
    }

    /// A separate result from structural completeness. Never rewrite verdicts.
    pub fn unexcepted_blocking(
        &self,
        baseline: &ReviewBaseline,
        approved_exceptions: &[ReviewException],
        now: i64,
    ) -> Result<Vec<RuleRef>, &'static str> {
        self.validate(baseline, approved_exceptions, now)?;
        Ok(self
            .verdicts
            .iter()
            .filter(|v| {
                v.outcome == VerdictOutcome::Violated
                    && baseline.rules.iter().any(|r| r.reference == v.reference && r.rule.severity == "blocking")
                    && !self.exceptions.iter().any(|e| e.reference == v.reference)
            })
            .map(|v| v.reference.clone())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::principles::Proposal;

    fn baseline() -> ReviewBaseline {
        let reference = RuleRef { id: "keep-boundaries".into(), version: 3 };
        ReviewBaseline {
            id: "snapshot-1".into(),
            request: ReviewRequest {
                realm: "home".into(),
                project: "project".into(),
                work: None,
                candidate_ref: "a".repeat(40),
                base_commit: "b".repeat(40),
                policy_revision: 7,
                policy_digest: "frozen-full-set".into(),
                principle_versions: vec![reference.clone()],
                criteria_refs: vec!["contract:4".into()],
                decision_refs: vec![],
                author_session: "author".into(),
                review_obligation: "review-1".into(),
                previous_baseline: None,
                reason: String::new(),
            },
            contract: Default::default(),
            scope_inputs: serde_json::json!({"projects":["project"]}),
            rules: vec![PolicyRule {
                reference,
                rule: Proposal { statement: "Keep the boundary".into(), severity: "blocking".into(), ..Default::default() },
            }],
            created_at: 1,
        }
    }

    fn receipt(b: &ReviewBaseline) -> IntegrationReceipt {
        IntegrationReceipt {
            review_obligation: b.request.review_obligation.clone(),
            baseline_id: b.id.clone(),
            candidate_ref: b.request.candidate_ref.clone(),
            reviewer_session: "independent".into(),
            verdicts: vec![Verdict {
                reference: b.request.principle_versions[0].clone(),
                outcome: VerdictOutcome::Violated,
                rationale: "The candidate crosses the boundary".into(),
                evidence_refs: vec!["candidate:src/line:7".into()],
            }],
            exceptions: vec![],
        }
    }

    #[test]
    fn explicit_no_bends_is_valid_but_missing_stale_and_partial_checks_are_not() {
        let b = baseline();
        let mut c = SelfCheck {
            project: "project".into(),
            artifact_ref: "doc:plan".into(),
            artifact_version: 2,
            policy_revision: b.request.policy_revision,
            policy_digest: b.request.policy_digest.clone(),
            principle_versions: b.request.principle_versions.clone(),
            bends: vec![],
        };
        assert!(c.validate(7, "frozen-full-set", &b.rules).is_ok());
        let mut v = serde_json::to_value(&c).unwrap();
        v.as_object_mut().unwrap().remove("bends");
        assert!(serde_json::from_value::<SelfCheck>(v).is_err());
        assert!(c.validate(8, "frozen-full-set", &b.rules).is_err());
        c.principle_versions.clear();
        assert!(c.validate(7, "frozen-full-set", &b.rules).is_err());
    }

    #[test]
    fn bends_need_exact_versions_evidence_and_mitigation_and_never_waive_rules() {
        let b = baseline();
        let mut c = SelfCheck {
            project: "project".into(),
            artifact_ref: "doc:plan".into(),
            artifact_version: 2,
            policy_revision: 7,
            policy_digest: "frozen-full-set".into(),
            principle_versions: b.request.principle_versions.clone(),
            bends: vec![Bend {
                principle_id: "keep-boundaries".into(),
                version: 3,
                reason: "Migration".into(),
                evidence_refs: vec!["doc:plan@2".into()],
                alternative_or_mitigation: "Keep old path while moving".into(),
                exception_needed: true,
            }],
        };
        assert!(c.validate(7, "frozen-full-set", &b.rules).is_ok());
        c.bends[0].evidence_refs.clear();
        assert!(c.validate(7, "frozen-full-set", &b.rules).is_err());
        assert_eq!(receipt(&b).unexcepted_blocking(&b, &[], 1).unwrap().len(), 1);
    }

    #[test]
    fn frozen_policy_survives_candidate_weakening_and_rebase_cannot_shed_blocking_rules() {
        let b = baseline();
        let r = receipt(&b);
        assert_eq!(r.unexcepted_blocking(&b, &[], 1).unwrap(), b.request.principle_versions);
        let mut next = b.clone();
        next.id = "snapshot-2".into();
        next.request.previous_baseline = Some(b.id.clone());
        next.request.reason = "Rebased".into();
        next.request.base_commit = "c".repeat(40);
        assert!(next.validate_rebase(&b).is_ok());
        next.rules[0].rule.severity = "advisory".into();
        assert!(next.validate_rebase(&b).is_err());
        next.rules.clear();
        next.request.principle_versions.clear();
        assert!(next.validate_rebase(&b).is_err());
        assert!(r.validate(&next, &[], 1).is_err());
    }

    #[test]
    fn missing_duplicate_or_unevidenced_verdict_and_same_author_are_incomplete() {
        let b = baseline();
        let mut r = receipt(&b);
        r.reviewer_session = b.request.author_session.clone();
        assert!(r.validate(&b, &[], 1).is_err());
        r.reviewer_session = "independent".into();
        r.verdicts.push(r.verdicts[0].clone());
        assert!(r.validate(&b, &[], 1).is_err());
        r.verdicts.pop();
        r.verdicts[0].evidence_refs.clear();
        assert!(r.validate(&b, &[], 1).is_err());
        r.verdicts.clear();
        assert!(r.validate(&b, &[], 1).is_err());
    }

    #[test]
    fn exceptions_require_authorized_exact_decisions_and_expire_on_candidate_or_baseline_change() {
        let b = baseline();
        let mut r = receipt(&b);
        let e = ReviewException {
            reference: b.request.principle_versions[0].clone(),
            baseline_id: b.id.clone(),
            candidate_ref: b.request.candidate_ref.clone(),
            base_commit: b.request.base_commit.clone(),
            decision_ref: "decision:42".into(),
            reason: "Explicit one-candidate exception".into(),
            valid_until: 100,
        };
        r.exceptions.push(e.clone());
        assert!(r.unexcepted_blocking(&b, &[], 1).is_err());
        assert!(r.unexcepted_blocking(&b, std::slice::from_ref(&e), 1).unwrap().is_empty());
        assert_eq!(r.verdicts[0].outcome, VerdictOutcome::Violated);
        assert!(r.validate(&b, std::slice::from_ref(&e), 100).is_err());
        r.candidate_ref = "c".repeat(40);
        assert!(r.validate(&b, std::slice::from_ref(&e), 1).is_err());
        r.candidate_ref = b.request.candidate_ref.clone();
        r.baseline_id = "changed".into();
        assert!(r.validate(&b, std::slice::from_ref(&e), 1).is_err());
    }

    #[test]
    fn missing_baseline_and_mutable_commit_names_cannot_validate() {
        let mut b = baseline();
        b.id.clear();
        assert!(receipt(&b).validate(&b, &[], 1).is_err());
        b = baseline();
        b.request.base_commit = "main".into();
        assert!(b.validate().is_err());
    }
}
