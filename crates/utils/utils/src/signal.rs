use std::{future::Future, pin::pin};
use tracing::{info, trace};

/// Runs the future to completion or until:
/// - `ctrl-c` is received.
/// - `SIGTERM` is received (unix only).
/// - A message is received on the given channel.
///
/// Returns the ShutdownReason that caused termination.
pub async fn run_until_ctrl_c_or_channel_message<F>(
    fut: F,
    channel: tokio::sync::mpsc::Receiver<irys_types::ShutdownReason>,
    service_name: &str,
) -> eyre::Result<irys_types::ShutdownReason>
where
    F: Future<Output = eyre::Result<()>>,
{
    let ctrl_c = tokio::signal::ctrl_c();

    #[cfg(unix)]
    {
        let mut stream = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        Ok(run_until_shutdown(fut, ctrl_c, stream.recv(), channel, service_name).await)
    }

    #[cfg(not(unix))]
    {
        Ok(run_until_shutdown(
            fut,
            ctrl_c,
            std::future::pending::<()>(),
            channel,
            service_name,
        )
        .await)
    }
}

pub(crate) async fn run_until_shutdown<F, C, T>(
    fut: F,
    ctrl_c: C,
    sigterm: T,
    mut channel: tokio::sync::mpsc::Receiver<irys_types::ShutdownReason>,
    service_name: &str,
) -> irys_types::ShutdownReason
where
    F: Future<Output = eyre::Result<()>>,
    C: Future,
    T: Future,
{
    let ctrl_c = pin!(ctrl_c);
    let sigterm = pin!(sigterm);
    let fut = pin!(fut);

    tokio::select! {
        _ = ctrl_c => {
            trace!("Received ctrl-c");
            irys_types::ShutdownReason::CtrlC
        },
        _ = sigterm => {
            trace!("Received SIGTERM");
            irys_types::ShutdownReason::SigTerm
        },
        reason = channel.recv() => {
            if let Some(reason) = reason {
                info!("Received termination message: {}", reason);
                reason
            } else {
                trace!("Received termination message (channel closed)");
                irys_types::ShutdownReason::ShutdownChannelClosed
            }
        },
        res = fut => {
            match res {
                Ok(()) => irys_types::ShutdownReason::ServiceCompleted(service_name.to_string()),
                Err(e) => irys_types::ShutdownReason::FatalError(e.to_string()),
            }
        },
    }
}
