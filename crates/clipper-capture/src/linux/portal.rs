//! xdg-desktop-portal ScreenCast session on a dedicated thread.
//!
//! `ashpd` runs on zbus' own executor thread (`async-std` feature), so no
//! tokio runtime is needed. The portal session must stay open for as long as
//! the PipeWire stream is used (closing it ends the stream), so a small thread
//! owns it, forwards the portal `Closed` signal, and closes the session when
//! the capture is dropped.

use std::os::fd::OwnedFd;
use std::sync::mpsc;
use std::thread::JoinHandle;

use ashpd::desktop::PersistMode;
use ashpd::desktop::screencast::{CursorMode, Screencast, SourceType};
use ashpd::{Error as PortalError, WindowIdentifier};
use futures_lite::StreamExt;
use futures_lite::future::{block_on, or};

use super::{CaptureError, CaptureTarget};

/// What to ask the portal for.
pub(super) struct PortalRequest {
    pub target: CaptureTarget,
    pub embed_cursor: bool,
    pub persist: bool,
    pub restore_token: Option<String>,
}

/// The one stream the portal granted.
pub(super) struct PortalStream {
    /// PipeWire remote with the portal's streams (dup'ed by `pipewiresrc`).
    pub fd: OwnedFd,
    pub node_id: u32,
    /// Logical size the portal reports, when it does.
    pub size: Option<(u32, u32)>,
    pub source_type: Option<SourceType>,
    pub restore_token: Option<String>,
}

/// Keeps the portal session open; closes it on drop.
pub(super) struct PortalSession {
    shutdown: async_channel::Sender<()>,
    thread: Option<JoinHandle<()>>,
}

impl Drop for PortalSession {
    fn drop(&mut self) {
        let _ = self.shutdown.try_send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Negotiates a screen cast with the portal. Blocks while the user answers
/// the selection dialog (no dialog when `restore_token` is still valid).
/// `on_closed` runs on the portal thread when the portal ends the session
/// (the user revoked the share, or the compositor went away).
pub(super) fn open(
    request: PortalRequest,
    on_closed: Box<dyn Fn() + Send + 'static>,
) -> Result<(PortalStream, PortalSession), CaptureError> {
    let (result_tx, result_rx) = mpsc::sync_channel::<Result<PortalStream, CaptureError>>(1);
    let (shutdown_tx, shutdown_rx) = async_channel::bounded::<()>(1);
    let thread = std::thread::Builder::new()
        .name("portal-screencast".into())
        .spawn(move || {
            block_on(run(request, result_tx, shutdown_rx, on_closed));
        })
        .map_err(|e| CaptureError::Portal(format!("could not start the portal thread: {e}")))?;
    let session = PortalSession {
        shutdown: shutdown_tx,
        thread: Some(thread),
    };
    match result_rx.recv() {
        Ok(Ok(stream)) => Ok((stream, session)),
        Ok(Err(error)) => Err(error),
        Err(_) => Err(CaptureError::Portal(
            "the portal thread ended unexpectedly".into(),
        )),
    }
}

async fn run(
    request: PortalRequest,
    result: mpsc::SyncSender<Result<PortalStream, CaptureError>>,
    shutdown: async_channel::Receiver<()>,
    on_closed: Box<dyn Fn() + Send + 'static>,
) {
    let screencast = match Screencast::new().await {
        Ok(screencast) => screencast,
        Err(error) => {
            let _ = result.send(Err(map_error(error)));
            return;
        }
    };
    let negotiated = negotiate(&screencast, &request).await;
    let (session, stream) = match negotiated {
        Ok(ok) => ok,
        Err(error) => {
            let _ = result.send(Err(error));
            return;
        }
    };
    let closed = session.receive_closed().await.ok();
    if result.send(Ok(stream)).is_err() {
        let _ = session.close().await;
        return;
    }
    // Hold the session until the capture is dropped or the portal closes it.
    let portal_closed = async {
        match closed {
            Some(mut stream) => {
                stream.next().await;
                true
            }
            None => std::future::pending().await,
        }
    };
    let shutdown_requested = async {
        let _ = shutdown.recv().await;
        false
    };
    if or(portal_closed, shutdown_requested).await {
        on_closed();
    }
    let _ = session.close().await;
}

async fn negotiate<'a>(
    screencast: &Screencast<'a>,
    request: &PortalRequest,
) -> Result<(ashpd::desktop::Session<'a, Screencast<'a>>, PortalStream), CaptureError> {
    let session = screencast.create_session().await.map_err(map_error)?;
    let source_types = match request.target {
        CaptureTarget::Monitor => SourceType::Monitor.into(),
        CaptureTarget::Window => SourceType::Window.into(),
    };
    let cursor = if request.embed_cursor {
        CursorMode::Embedded
    } else {
        CursorMode::Hidden
    };
    let persist = if request.persist {
        PersistMode::ExplicitlyRevoked
    } else {
        PersistMode::DoNot
    };
    screencast
        .select_sources(
            &session,
            cursor,
            source_types,
            false,
            request.restore_token.as_deref(),
            persist,
        )
        .await
        .map_err(map_error)?
        .response()
        .map_err(map_error)?;
    let streams = screencast
        .start(&session, None::<&WindowIdentifier>)
        .await
        .map_err(map_error)?
        .response()
        .map_err(map_error)?;
    let Some(first) = streams.streams().first() else {
        let _ = session.close().await;
        return Err(CaptureError::SourceUnavailable(
            "the portal returned no stream".into(),
        ));
    };
    let fd = screencast
        .open_pipe_wire_remote(&session)
        .await
        .map_err(map_error)?;
    let stream = PortalStream {
        fd,
        node_id: first.pipe_wire_node_id(),
        size: first
            .size()
            .map(|(w, h)| (w.max(0) as u32, h.max(0) as u32)),
        source_type: first.source_type(),
        restore_token: streams.restore_token().map(str::to_owned),
    };
    Ok((session, stream))
}

fn map_error(error: PortalError) -> CaptureError {
    match error {
        PortalError::Response(ashpd::desktop::ResponseError::Cancelled) => CaptureError::Cancelled,
        PortalError::PortalNotFound(_) => CaptureError::Unsupported,
        other => CaptureError::Portal(other.to_string()),
    }
}
