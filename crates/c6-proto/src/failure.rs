use crate::{ErrorEvent, Failure, FailureCode, FailureEffect, TurnEndReason, TurnEnded};

impl Failure {
    pub fn new(code: FailureCode, effect: FailureEffect, detail: String) -> Self {
        Self { code: code as i32, effect: effect as i32, detail, ..Default::default() }
    }

    pub fn summary(&self) -> String {
        let label = self.code().as_str_name().trim_start_matches("FAILURE_CODE_").to_ascii_lowercase();
        format!("{label}: {}", self.detail)
    }
}

impl ErrorEvent {
    pub fn new(message: String) -> Self {
        Self::classified(message, FailureCode::Internal)
    }

    pub fn classified(message: String, code: FailureCode) -> Self {
        Self { failure: Some(Failure::new(code, FailureEffect::Unknown, message.clone())), message }
    }
}

impl TurnEnded {
    pub fn new(turn: u64, reason: TurnEndReason) -> Self {
        let failure = match reason {
            TurnEndReason::WorkerRestarted => {
                Some(Failure::new(FailureCode::WorkerRestarted, FailureEffect::Unknown, "Worker restarted during this turn".into()))
            }
            TurnEndReason::Interrupted => Some(Failure::new(FailureCode::Cancelled, FailureEffect::Unknown, "Interrupted".into())),
            TurnEndReason::Error => Some(Failure::new(FailureCode::Internal, FailureEffect::Unknown, "Turn failed".into())),
            _ => None,
        };
        Self { turn, reason: reason as i32, failure }
    }
}
