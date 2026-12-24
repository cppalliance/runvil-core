//! WebSocket route driving the realtime transcription session loop.

use std::collections::VecDeque;
use std::time::Duration;

#[cfg(feature = "test-fixtures")]
use std::sync::Arc;
#[cfg(feature = "test-fixtures")]
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::extract::State;
use axum::extract::ws::{CloseFrame, Message, WebSocket, WebSocketUpgrade, close_code};
use axum::http::{StatusCode, Uri};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_util::{FutureExt as _, SinkExt as _, StreamExt as _};
use tokio::sync::mpsc;
use tokio_util::bytes::BytesMut;

use super::Session;
#[cfg(feature = "test-fixtures")]
use super::item::FinalizationError;
use super::local::{OpenSessionError, RealtimeSession};
use super::query;
use super::registry::{RegisterError, SessionRegistration, SessionRegistry};
use super::result_mailbox::MailboxError;
use super::session::SessionError;
use super::wire::{ClientError, ClientEvent, ServerEvent, parse_frame};
use crate::audio::{AudioChunk, AudioError};
use crate::generation::{GenerationLease, GenerationState};
use crate::take::TakeFailure;

const SEND_DEADLINE: Duration = Duration::from_millis(500);

#[cfg(feature = "test-fixtures")]
#[derive(Clone, Copy, Debug)]
pub(crate) enum ForcedPrecommitFailure {
    Transcription,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct RoutePolicy {
    #[cfg(feature = "test-fixtures")]
    blocked_send: Option<Arc<BlockedSend>>,
    #[cfg(feature = "test-fixtures")]
    forced_precommit_failure: Option<ForcedPrecommitFailure>,
    #[cfg(feature = "test-fixtures")]
    forced_finish_ready_failure: bool,
}

#[cfg(feature = "test-fixtures")]
#[derive(Debug)]
struct BlockedSend {
    after: usize,
    attempted: AtomicUsize,
}

#[cfg_attr(
    not(feature = "test-fixtures"),
    expect(
        clippy::unused_self,
        reason = "production uses the same route loop with a zero-sized, inactive fixture policy"
    )
)]
impl RoutePolicy {
    #[cfg(feature = "test-fixtures")]
    pub(crate) fn blocking_after(after: usize) -> Self {
        Self {
            blocked_send: Some(Arc::new(BlockedSend {
                after,
                attempted: AtomicUsize::new(0),
            })),
            forced_precommit_failure: None,
            forced_finish_ready_failure: false,
        }
    }

    #[cfg(feature = "test-fixtures")]
    pub(crate) fn force_precommit_failure(&mut self, failure: ForcedPrecommitFailure) {
        self.forced_precommit_failure = Some(failure);
    }

    #[cfg(feature = "test-fixtures")]
    pub(crate) fn force_finish_ready_failure(&mut self) {
        self.forced_finish_ready_failure = true;
    }

    /// The failure that replaces the completion pass's `finish_ready` once
    /// the session holds a committed item.
    fn finish_ready_failure(&self, session: &Session) -> Option<SessionError> {
        #[cfg(feature = "test-fixtures")]
        if self.forced_finish_ready_failure && session.committed_count() > 0 {
            return Some(SessionError::Finalization(FinalizationError::NotFinalizing));
        }
        #[cfg(not(feature = "test-fixtures"))]
        let _ = session;
        None
    }

    fn precommit_failure(&self) -> Option<TakeFailure> {
        #[cfg(feature = "test-fixtures")]
        if let Some(failure) = self.forced_precommit_failure {
            return Some(match failure {
                ForcedPrecommitFailure::Transcription => TakeFailure::WorkerUnavailable,
            });
        }
        None
    }

    fn blocks_next(&self) -> bool {
        #[cfg(feature = "test-fixtures")]
        if let Some(blocked) = &self.blocked_send {
            return blocked.attempted.fetch_add(1, Ordering::Relaxed) >= blocked.after;
        }
        false
    }
}

pub(crate) fn routes(endpoint: crate::SpeechEndpoint) -> Router {
    Router::new()
        .route("/v1/realtime", get(upgrade))
        .with_state(endpoint)
}

async fn upgrade(
    State(endpoint): State<crate::SpeechEndpoint>,
    uri: Uri,
    websocket: WebSocketUpgrade,
) -> Response {
    if query::validate(uri.query()).is_err() {
        return StatusCode::BAD_REQUEST.into_response();
    }
    endpoint.upgrade_realtime(websocket)
}

pub(crate) fn upgrade_realtime(
    state: &GenerationState,
    registry: &SessionRegistry,
    policy: RoutePolicy,
    websocket: WebSocketUpgrade,
) -> Response {
    // Reserve capacity before returning 101, but never keep the runtime alive
    // waiting for the HTTP server to complete an upgrade. Shutdown can run
    // while middleware still holds the response. Publication is one-shot.
    let registration = match admit(state, registry) {
        Ok((registration, _)) => registration,
        Err(OpenSessionError::Unavailable) => {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        Err(OpenSessionError::AtCapacity) => return StatusCode::TOO_MANY_REQUESTS.into_response(),
        Err(OpenSessionError::NoRuntime(_)) => {
            return StatusCode::INTERNAL_SERVER_ERROR.into_response();
        }
    };
    let state = state.clone();
    websocket.on_upgrade(move |socket| async move {
        let mut transport = Transport::Socket {
            socket: Box::new(socket),
            batch: BytesMut::new(),
            pending: VecDeque::new(),
        };
        if let Some(generation) = state.active() {
            run_session(transport, registration, generation, policy).await;
        } else {
            transport.shutdown(&policy).await;
        }
    })
}

fn admit(
    state: &GenerationState,
    registry: &SessionRegistry,
) -> Result<(SessionRegistration, GenerationLease), OpenSessionError> {
    let generation = state
        .active()
        .filter(GenerationLease::has_final_pass)
        .ok_or(OpenSessionError::Unavailable)?;
    let registration = registry
        .register()
        .map_err(|RegisterError::AtCapacity| OpenSessionError::AtCapacity)?;
    Ok((registration, generation))
}

pub(crate) fn open_local(
    state: &GenerationState,
    registry: &SessionRegistry,
    policy: RoutePolicy,
) -> Result<RealtimeSession, OpenSessionError> {
    let runtime = tokio::runtime::Handle::try_current().map_err(OpenSessionError::NoRuntime)?;
    let (registration, generation) = admit(state, registry)?;
    let (commands, incoming) = mpsc::channel(8);
    let (outgoing, events) = mpsc::channel(8);
    runtime.spawn(run_session(
        Transport::Local {
            incoming,
            outgoing,
            pending: VecDeque::new(),
        },
        registration,
        generation,
        policy,
    ));
    Ok(RealtimeSession::new(commands, events))
}

const MAX_BATCH: usize = 8;
const SHORT_BASE64: usize = 6_400;

pub(super) enum Incoming {
    Wire(Message),
    Event(Result<ClientEvent, ClientError>),
    Pcm(Vec<i16>),
}

impl Incoming {
    fn from_frame(message: Message, batch: &mut BytesMut) -> Self {
        // Allow room for the JSON envelope around 100 ms of Base64 audio.
        // Defer larger frames to the regular receive loop.
        let Message::Text(text) = &message else {
            return Self::Wire(message);
        };
        if text.len() > 8 * 1024 {
            return Self::Wire(message);
        }
        let mut event = parse_frame(text);
        if let Ok(ClientEvent::Append { audio, .. }) = &mut event
            && audio.len() <= SHORT_BASE64
        {
            // Holding a slice of the frame across the next read pins the
            // WebSocket receive buffer. Stage short payloads together so
            // the socket can reclaim its buffer after every frame.
            const CAPACITY: usize = MAX_BATCH * SHORT_BASE64;
            if !batch.try_reclaim(CAPACITY) && batch.capacity() < audio.len() {
                batch.reserve(CAPACITY);
            }
            batch.extend_from_slice(audio);
            *audio = batch.split().freeze();
        }
        Self::Event(event)
    }

    // At most 100 ms of 24 kHz mono PCM per additional append.
    fn is_short_append(&self) -> bool {
        match self {
            Self::Pcm(samples) => samples.len() <= 2_400,
            Self::Event(Ok(ClientEvent::Append { audio, .. })) => audio.len() <= SHORT_BASE64,
            _ => false,
        }
    }
}

enum Transport {
    Socket {
        socket: Box<WebSocket>,
        batch: BytesMut,
        pending: VecDeque<Incoming>,
    },
    Local {
        incoming: mpsc::Receiver<Incoming>,
        pending: VecDeque<Incoming>,
        outgoing: mpsc::Sender<ServerEvent>,
    },
}

impl Transport {
    async fn shutdown(&mut self, policy: &RoutePolicy) {
        let close = CloseFrame {
            code: close_code::AWAY,
            reason: "speech service shutting down".into(),
        };
        send_message(self, Message::Close(Some(close)), policy).await;
    }

    async fn recv(&mut self) -> Option<Incoming> {
        match self {
            Self::Socket {
                socket,
                pending,
                batch,
            } => match pending.pop_front() {
                Some(command) => Some(command),
                None => Some(Incoming::from_frame(socket.next().await?.ok()?, batch)),
            },
            Self::Local {
                incoming,
                outgoing,
                pending,
            } => tokio::select! {
                biased;
                () = outgoing.closed() => None,
                command = async {
                    match pending.pop_front() {
                        Some(command) => Some(command),
                        None => incoming.recv().await,
                    }
                } => command,
            },
        }
    }

    fn pending(&mut self) -> &mut VecDeque<Incoming> {
        match self {
            Self::Socket { pending, .. } | Self::Local { pending, .. } => pending,
        }
    }

    /// Never wait to fill a batch. Keep the first other command for the
    /// next turn, along with any appends left over after a validation error.
    fn queued_appends(&mut self) -> VecDeque<Incoming> {
        let mut queued = std::mem::take(self.pending());
        if !queued.is_empty() {
            return queued;
        }
        while queued.len() < MAX_BATCH - 1 {
            let Some(command) = self.recv().now_or_never().flatten() else {
                break;
            };
            let more = command.is_short_append();
            queued.push_back(command);
            if !more {
                break;
            }
        }
        queued
    }
}

async fn run_session(
    mut socket: Transport,
    registration: SessionRegistration,
    generation: GenerationLease,
    policy: RoutePolicy,
) {
    let mut session = Session::new(registration, Some(generation.clone()));
    if !send_event(&mut socket, session.created_event(), &policy).await {
        return;
    }
    let mut completions = tokio::time::interval(Duration::from_millis(10));
    completions.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut interims = tokio::time::interval_at(
        tokio::time::Instant::now() + generation.interval(),
        generation.interval(),
    );
    interims.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        if let Some(error) = policy.finish_ready_failure(&session) {
            end_session(&mut socket, &session, &error, &policy).await;
            return;
        }
        tokio::select! {
            biased;
            () = generation.cancelled() => {
                socket.shutdown(&policy).await;
                return;
            }
            _ = completions.tick(), if session.needs_completion_tick() => {
                if let Err(error) = session.reap_canceled().await {
                    let error = session_error(&error, None);
                    if !send_client_error(&mut socket, &session, error, &policy).await {
                        return;
                    }
                }
                if session.interim_finished() {
                    let update = session.finish_interim().await;
                    if !send_update(&mut socket, &session, update, &policy).await {
                        return;
                    }
                    if let Err(error) = session.catch_up_interim() {
                        end_session(&mut socket, &session, &error, &policy).await;
                        return;
                    }
                }
                let update = session.finalized_update();
                if !send_update(&mut socket, &session, update, &policy).await {
                    return;
                }
            }
            ready = session.finish_ready() => {
                let events = match ready {
                    Ok(events) => events,
                    Err(error) => {
                        end_session(&mut socket, &session, &error, &policy).await;
                        return;
                    }
                };
                if !send_events(&mut socket, events, &policy).await {
                    return;
                }
            }
            _ = interims.tick() => {
                if let Err(error) = session.schedule_interim() {
                    end_session(&mut socket, &session, &error, &policy).await;
                    return;
                }
            }
            incoming = socket.recv() => {
                let Some(message) = incoming else {
                    return;
                };
                if !handle_message(&mut socket, &mut session, message, &policy).await {
                    return;
                }
            }
        }
    }
}

/// Ends a session the speech service cannot continue. The client gets a
/// `server_error` event naming the cause and then a close frame with code
/// 1011, and the end is logged once at error level.
async fn end_session(
    socket: &mut Transport,
    session: &Session,
    error: &SessionError,
    policy: &RoutePolicy,
) {
    let client_error = session_error(error, None).into_session_end(&error.to_string());
    session.log_end(client_error.code(), error);
    if send_client_error(socket, session, client_error, policy).await {
        let close = CloseFrame {
            code: close_code::ERROR,
            reason: "speech session ended".into(),
        };
        send_message(socket, Message::Close(Some(close)), policy).await;
    }
}

async fn handle_message(
    socket: &mut Transport,
    session: &mut Session,
    incoming: Incoming,
    policy: &RoutePolicy,
) -> bool {
    let message = match incoming {
        Incoming::Wire(message) => message,
        Incoming::Event(event) => return handle_event(socket, session, event, policy).await,
        Incoming::Pcm(samples) => {
            return append_audio(socket, session, AudioChunk::Pcm(samples), None, policy).await;
        }
    };
    match message {
        Message::Text(text) => handle_event(socket, session, parse_frame(&text), policy).await,
        Message::Binary(_) => {
            send_client_error(
                socket,
                session,
                ClientError::request(
                    "invalid_frame",
                    "Realtime client events must be JSON text",
                    None,
                    None,
                ),
                policy,
            )
            .await
        }
        Message::Ping(_) | Message::Close(_) => {
            // Tungstenite queues the automatic reply on read. Flush it before
            // dropping a closing socket or waiting for the next client event.
            let Transport::Socket { socket, .. } = socket else {
                unreachable!("control frames only arrive over WebSockets")
            };
            let flushed = send_bounded(async { socket.flush().await.is_ok() }, policy).await;
            flushed && matches!(message, Message::Ping(_))
        }
        Message::Pong(_) => true,
    }
}

async fn handle_event(
    socket: &mut Transport,
    session: &mut Session,
    event: Result<ClientEvent, ClientError>,
    policy: &RoutePolicy,
) -> bool {
    let event = match event {
        Ok(event) => event,
        Err(error) => return send_client_error(socket, session, error, policy).await,
    };
    let result = match event {
        ClientEvent::SessionUpdate { patch, .. } => {
            session.update(patch);
            Ok(vec![session.updated_event()])
        }
        ClientEvent::Append { audio, event_id } => {
            return append_audio(socket, session, AudioChunk::Base64(audio), event_id, policy)
                .await;
        }
        ClientEvent::Clear { event_id } => session
            .clear()
            .map(|()| vec![session.cleared_event()])
            .map_err(|error| session_error(&error, event_id)),
        ClientEvent::Commit { event_id } => {
            // A caption that finished between ticks belongs to the take,
            // independently of whether the commit succeeds.
            if session.interim_finished() {
                let update = session.finish_interim().await;
                if !send_update(socket, session, update, policy).await {
                    return false;
                }
            }
            commit_events(session).map_err(|error| session_error(&error, event_id))
        }
    };
    match result {
        Ok(events) => send_events(socket, events, policy).await,
        Err(error) => send_client_error(socket, session, error, policy).await,
    }
}

async fn append_audio(
    socket: &mut Transport,
    session: &mut Session,
    audio: AudioChunk,
    event_id: Option<String>,
    policy: &RoutePolicy,
) -> bool {
    // Keep chunk boundaries for validation, budget checks and error IDs.
    // One blocking job owns the take, and stops at the first failed append.
    let mut pending = if policy.precommit_failure().is_none() {
        socket.queued_appends()
    } else {
        VecDeque::new()
    };
    let start = session.append_job(audio);
    let job = tokio::task::spawn_blocking(move || {
        let (mut input, mut result) = start();
        let mut id = event_id;
        if let Some(input) = &mut input {
            while result.is_ok() {
                let Some(next) = pending.pop_front_if(|cmd| cmd.is_short_append()) else {
                    break;
                };
                let (audio, event_id) = match next {
                    Incoming::Pcm(samples) => (AudioChunk::Pcm(samples), None),
                    Incoming::Event(Ok(ClientEvent::Append { audio, event_id })) => {
                        (AudioChunk::Base64(audio), event_id)
                    }
                    _ => unreachable!("only audio appends are batched"),
                };
                id = event_id;
                result = Session::append_existing(input, audio);
            }
        }
        (input, pending, id, result)
    })
    .await;
    let (input, remaining, event_id, result) = match job {
        Ok(output) => output,
        Err(error) => {
            let error =
                SessionError::Inference(runvil_speech_engine::TranscribeError::inference(error));
            end_session(socket, session, &error, policy).await;
            return false;
        }
    };
    session.restore_input(input);
    *socket.pending() = remaining;
    let result = result.and_then(|()| {
        if let Some(failure) = policy.precommit_failure() {
            session.record_pending_failure(failure)?;
        }
        Ok(())
    });
    match result {
        Ok(()) => true,
        Err(error) => {
            send_client_error(socket, session, session_error(&error, event_id), policy).await
        }
    }
}

fn commit_events(session: &mut Session) -> Result<Vec<ServerEvent>, SessionError> {
    let receipt = session.commit()?;
    let mut events = Vec::from(session.committed_events(&receipt));
    events.extend(session.take_pending_interim(receipt.item_id()));
    events.extend(session.drain_events());
    Ok(events)
}

fn session_error(error: &SessionError, client_event_id: Option<String>) -> ClientError {
    match error {
        SessionError::Audio(AudioError::InvalidBase64(_)) => ClientError::request(
            "invalid_base64_audio",
            "Audio must be valid Base64",
            Some("audio"),
            client_event_id,
        ),
        SessionError::Audio(AudioError::AppendTooLarge { .. }) => ClientError::request(
            "audio_append_too_large",
            "Decoded audio exceeds the 15 MiB append limit",
            Some("audio"),
            client_event_id,
        ),
        SessionError::Audio(AudioError::IncompletePcm16Sample) => ClientError::request(
            "invalid_pcm_audio",
            "PCM16 audio ends with an incomplete sample",
            Some("audio"),
            client_event_id,
        ),
        SessionError::Audio(AudioError::BufferTooLong {
            maximum_seconds,
            retained_ms,
            requested_ms,
        }) => ClientError::overload(
            "too_much_unfinalized_audio",
            format!(
                "Unfinalized audio exceeds {maximum_seconds} seconds: {retained_ms} ms retained, {requested_ms} ms requested"
            ),
            Some("audio"),
            client_event_id,
        ),
        SessionError::Audio(AudioError::CommitTooShort { .. }) => ClientError::request(
            "audio_too_short",
            "A commit requires at least 100 ms of audio",
            Some("audio"),
            client_event_id,
        ),
        SessionError::CommittedItemsAtCapacity => ClientError::overload(
            "too_many_committed_items",
            "At most four committed items may finalize concurrently",
            None,
            client_event_id,
        ),
        SessionError::PendingPrecommitFailure(_) => ClientError::request(
            "precommit_transcription_failed",
            "Further appends are rejected after accurate precommit failure",
            Some("audio"),
            client_event_id,
        ),
        SessionError::CancelJoinAtCapacity => ClientError::overload(
            "audio_queue_lag",
            "Audio queue lag exceeds two seconds",
            Some("audio"),
            client_event_id,
        ),
        SessionError::NoInput => ClientError::request(
            "input_audio_buffer_empty",
            "The input audio buffer is empty",
            Some("audio"),
            client_event_id,
        ),
        SessionError::EpochExhausted
        | SessionError::CanceledTaskFailed
        | SessionError::GenerationUnavailable
        | SessionError::Inference(_)
        | SessionError::Finalization(_)
        | SessionError::Mailbox(MailboxError::TerminalAlreadySet | MailboxError::UnknownItem) => {
            ClientError::server(
                "internal_error",
                "Transcription failed",
                None,
                client_event_id,
            )
        }
    }
}
async fn send_update(
    socket: &mut Transport,
    session: &Session,
    update: Result<Option<ServerEvent>, SessionError>,
    policy: &RoutePolicy,
) -> bool {
    match update {
        Ok(Some(event)) => send_event(socket, event, policy).await,
        Ok(None) => true,
        Err(error) => send_client_error(socket, session, session_error(&error, None), policy).await,
    }
}
async fn send_events(
    socket: &mut Transport,
    events: Vec<ServerEvent>,
    policy: &RoutePolicy,
) -> bool {
    for event in events {
        if !send_event(socket, event, policy).await {
            return false;
        }
    }
    true
}
async fn send_client_error(
    socket: &mut Transport,
    session: &Session,
    error: ClientError,
    policy: &RoutePolicy,
) -> bool {
    send_event(
        socket,
        error.into_server_event(session.next_event_id()),
        policy,
    )
    .await
}

async fn send_event(socket: &mut Transport, event: ServerEvent, policy: &RoutePolicy) -> bool {
    match socket {
        Transport::Socket { .. } => match serde_json::to_string(&event) {
            Ok(text) => send_message(socket, Message::Text(text.into()), policy).await,
            Err(_) => false,
        },
        Transport::Local { outgoing, .. } => {
            send_bounded(async { outgoing.send(event).await.is_ok() }, policy).await
        }
    }
}

async fn send_message(socket: &mut Transport, message: Message, policy: &RoutePolicy) -> bool {
    if let Transport::Socket { socket, .. } = socket {
        return send_bounded(async { socket.send(message).await.is_ok() }, policy).await;
    }
    true
}

async fn send_bounded(send: impl Future<Output = bool>, policy: &RoutePolicy) -> bool {
    tokio::time::timeout(SEND_DEADLINE, async {
        if policy.blocks_next() {
            std::future::pending::<()>().await;
        }
        send.await
    })
    .await
    .unwrap_or(false)
}

#[cfg(test)]
#[path = "route-tests.rs"]
mod tests;
