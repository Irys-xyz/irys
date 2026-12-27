#[derive(Debug, Clone)]
pub enum ShutdownReason {
    FatalError(String),
    ServiceCompleted(String),
    // OS / external signals
    SigInt,
    SigTerm,
    CtrlC,
    CancellationToken,
    // Internal lifecycle events
    ServiceExited,
    RethTaskManager,
    RethExit,
    VdfExited,
    ShutdownChannelClosed,
    ApiReadinessFailed,
    InitialSyncFailed,
}

impl ShutdownReason {
    pub fn as_label(&self) -> &'static str {
        match self {
            Self::FatalError(_) => "fatal_error",
            Self::ServiceCompleted(_) => "service_completed",
            Self::SigInt | Self::SigTerm | Self::CtrlC | Self::CancellationToken => "signal",
            Self::ServiceExited
            | Self::RethTaskManager
            | Self::RethExit
            | Self::VdfExited
            | Self::ShutdownChannelClosed
            | Self::ApiReadinessFailed
            | Self::InitialSyncFailed => "lifecycle",
        }
    }

    /// Returns `true` when the node stopped due to a crash, panic, or unexpected
    /// subsystem exit rather than an operator signal or planned stop.
    pub fn is_abnormal(&self) -> bool {
        match self {
            Self::SigInt
            | Self::SigTerm
            | Self::CtrlC
            | Self::CancellationToken
            | Self::ServiceCompleted(_) => false,
            Self::FatalError(_)
            | Self::ServiceExited
            | Self::RethTaskManager
            | Self::RethExit
            | Self::VdfExited
            | Self::ShutdownChannelClosed
            | Self::ApiReadinessFailed
            | Self::InitialSyncFailed => true,
        }
    }
}

impl std::fmt::Display for ShutdownReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::FatalError(e) => write!(f, "fatal error: {e}"),
            Self::ServiceCompleted(service) => write!(f, "service completed: {service}"),
            Self::SigInt => write!(f, "SIGINT"),
            Self::SigTerm => write!(f, "SIGTERM"),
            Self::CtrlC => write!(f, "ctrl-c"),
            Self::CancellationToken => write!(f, "cancellation token"),
            Self::ServiceExited => write!(f, "service exited"),
            Self::RethTaskManager => write!(f, "reth task manager exited"),
            Self::RethExit => write!(f, "reth node exited"),
            Self::VdfExited => write!(f, "VDF thread exited"),
            Self::ShutdownChannelClosed => write!(f, "shutdown channel closed"),
            Self::ApiReadinessFailed => write!(f, "API readiness check failed"),
            Self::InitialSyncFailed => write!(f, "initial sync failed"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shutdown_reason_abnormal_classification() {
        assert!(!ShutdownReason::SigInt.is_abnormal());
        assert!(!ShutdownReason::SigTerm.is_abnormal());
        assert!(!ShutdownReason::CtrlC.is_abnormal());
        assert!(!ShutdownReason::CancellationToken.is_abnormal());
        assert!(!ShutdownReason::ServiceCompleted("done".into()).is_abnormal());

        assert!(ShutdownReason::FatalError("panic".into()).is_abnormal());
        assert!(ShutdownReason::ServiceExited.is_abnormal());
        assert!(ShutdownReason::RethTaskManager.is_abnormal());
        assert!(ShutdownReason::RethExit.is_abnormal());
        assert!(ShutdownReason::VdfExited.is_abnormal());
        assert!(ShutdownReason::ShutdownChannelClosed.is_abnormal());
        assert!(ShutdownReason::ApiReadinessFailed.is_abnormal());
        assert!(ShutdownReason::InitialSyncFailed.is_abnormal());
    }
}
