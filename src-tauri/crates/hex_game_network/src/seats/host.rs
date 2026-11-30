//! Isolated `/1` host acceptor. This is not used by the live match session.

use super::{Admission, JoinRateLimiter, SeatBook};
use crate::handshake::{
    HANDSHAKE_ALPN, HandshakeMessage, Hello, MatchNeeds, RefusedJoin, Role, decide,
};
use crate::protocol::{DEFAULT_FRAME_CAP, read_frame, write_frame};
use iroh::{Endpoint, endpoint::Connection};
use std::{
    io::Cursor,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{sync::Semaphore, time::timeout};

/// Caller-selected resource bounds for unfinished handshakes.
pub struct HostLimits {
    pub max_handshakes: usize,
    pub handshake_timeout: Duration,
}

struct State {
    book: SeatBook,
    limiter: JoinRateLimiter,
    connection: Option<Connection>,
    pending: Option<Connection>,
}

/// Owns the admission state for one match. The supplied endpoint must accept
/// [`crate::handshake::HANDSHAKE_ALPN`]; it may use a persisted Iroh secret key.
pub struct HostAcceptor {
    hello: Hello,
    needs: MatchNeeds,
    state: Mutex<State>,
    permits: Arc<Semaphore>,
    handshake_timeout: Duration,
    #[cfg(test)]
    before_reply: Mutex<
        Option<(
            tokio::sync::oneshot::Sender<()>,
            tokio::sync::oneshot::Receiver<bool>,
        )>,
    >,
}

impl HostAcceptor {
    pub fn new(book: SeatBook, hello: Hello, needs: MatchNeeds, limits: HostLimits) -> Self {
        Self {
            hello,
            needs,
            state: Mutex::new(State {
                book,
                limiter: JoinRateLimiter::default(),
                connection: None,
                pending: None,
            }),
            permits: Arc::new(Semaphore::new(limits.max_handshakes)),
            handshake_timeout: limits.handshake_timeout,
            #[cfg(test)]
            before_reply: Mutex::new(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        handshake::{HANDSHAKE_ALPN, Protocol, Supports},
        protocol::Version,
        seats::load_or_create_secret_key,
    };
    use iroh::{RelayMode, SecretKey, endpoint::presets};
    use std::{collections::BTreeSet, path::PathBuf};

    const INVITE: &str = "11111111111111111111111111111111";
    const WRONG: &str = "22222222222222222222222222222222";

    fn hello(role: Role, invite: &str) -> Hello {
        Hello {
            v: Version,
            role,
            protocol: Protocol {
                name: "hgs-match".into(),
                major: 1,
                minor: 0,
            },
            build: "test".into(),
            rules_revision: 1,
            supports: Supports {
                setup_versions: vec![1],
                profile_schemas: vec![],
                approval_modes: vec![],
                dice_schemes: vec![],
                save_records: vec![1],
                match_files: vec![1],
            },
            invite: invite.into(),
            nonce: "0123456789abcdef0123456789abcdef".into(),
        }
    }

    async fn endpoint(key: SecretKey) -> Endpoint {
        Endpoint::builder(presets::Minimal)
            .secret_key(key)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![HANDSHAKE_ALPN.to_vec()])
            .bind()
            .await
            .unwrap()
    }

    struct Fixture {
        endpoint: Endpoint,
        host: Arc<HostAcceptor>,
        task: tokio::task::JoinHandle<()>,
    }

    impl Fixture {
        async fn new() -> Self {
            let endpoint = endpoint(SecretKey::generate()).await;
            let host = Arc::new(HostAcceptor::new(
                SeatBook::new([0x11; 16]),
                hello(Role::Host, ""),
                MatchNeeds {
                    setup_version: 1,
                    profile_schemas: BTreeSet::new(),
                    approval_modes: BTreeSet::new(),
                    dice_scheme: None,
                },
                HostLimits {
                    max_handshakes: 16,
                    handshake_timeout: Duration::from_secs(10),
                },
            ));
            let task = tokio::spawn(host.clone().run(endpoint.clone()));
            Self {
                endpoint,
                host,
                task,
            }
        }

        async fn join(&self, guest: &Endpoint, invite: &str) -> (Connection, HandshakeMessage) {
            let connection = guest
                .connect(self.endpoint.addr(), HANDSHAKE_ALPN)
                .await
                .unwrap();
            let (mut send, mut recv) = connection.open_bi().await.unwrap();
            let mut frame = Vec::new();
            write_frame(
                &mut frame,
                &HandshakeMessage::Hello(hello(Role::Guest, invite)),
            )
            .unwrap();
            send.write_all(&frame).await.unwrap();
            send.finish().unwrap();
            let bytes = timeout(
                Duration::from_secs(10),
                recv.read_to_end(DEFAULT_FRAME_CAP + 4),
            )
            .await
            .unwrap()
            .unwrap();
            let response = read_frame(&mut Cursor::new(bytes)).unwrap();
            (connection, response)
        }

        async fn stop(self) {
            self.endpoint.close().await;
            self.task.await.unwrap();
        }
    }

    fn assert_hello(message: HandshakeMessage) {
        assert!(matches!(
            message,
            HandshakeMessage::Hello(Hello {
                role: Role::Host,
                ..
            })
        ));
    }

    fn assert_refused(message: HandshakeMessage, code: &str) {
        let HandshakeMessage::RefusedJoin(refusal) = message else {
            panic!("expected refusal")
        };
        assert_eq!(refusal.code, code);
    }

    #[tokio::test]
    async fn third_endpoint_is_refused() {
        let fixture = Fixture::new().await;
        let guest = endpoint(SecretKey::generate()).await;
        let third = endpoint(SecretKey::generate()).await;
        let (_connection, response) = fixture.join(&guest, INVITE).await;
        assert_hello(response);
        let (_connection, response) = fixture.join(&third, INVITE).await;
        assert_refused(response, "seat_taken");
        guest.close().await;
        third.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn wrong_invite_is_refused() {
        let fixture = Fixture::new().await;
        let guest = endpoint(SecretKey::generate()).await;
        let (_connection, response) = fixture.join(&guest, WRONG).await;
        assert_refused(response, "bad_invite");
        assert!(fixture.host.seat_book().bound_guest().is_none());
        guest.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn rejoin_replaces_and_closes_old_connection() {
        let fixture = Fixture::new().await;
        let guest = endpoint(SecretKey::generate()).await;
        let (old, response) = fixture.join(&guest, INVITE).await;
        assert_hello(response);
        let (_new, response) = fixture.join(&guest, "").await;
        assert_hello(response);
        timeout(Duration::from_secs(10), old.closed())
            .await
            .unwrap();
        assert_eq!(
            fixture.host.current_connection().unwrap().remote_id(),
            guest.id()
        );
        guest.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn accepts_after_refused_and_malformed_connections() {
        let fixture = Fixture::new().await;
        let bad = endpoint(SecretKey::generate()).await;
        let guest = endpoint(SecretKey::generate()).await;
        let (_connection, response) = fixture.join(&bad, WRONG).await;
        assert_refused(response, "bad_invite");
        let malformed = bad
            .connect(fixture.endpoint.addr(), HANDSHAKE_ALPN)
            .await
            .unwrap();
        let (mut send, _) = malformed.open_bi().await.unwrap();
        send.write_all(&[0, 0, 0, 1, b'!']).await.unwrap();
        send.finish().unwrap();
        timeout(Duration::from_secs(10), malformed.closed())
            .await
            .unwrap();
        let (_connection, response) = fixture.join(&guest, INVITE).await;
        assert_hello(response);
        bad.close().await;
        guest.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn restarted_guest_with_stored_key_is_readmitted() {
        let fixture = Fixture::new().await;
        let dir =
            PathBuf::from("target").join(format!("n5-key-test-{}", SecretKey::generate().public()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = load_or_create_secret_key(&dir).unwrap();
        let guest = endpoint(key).await;
        let (_connection, response) = fixture.join(&guest, INVITE).await;
        assert_hello(response);
        guest.close().await;
        let guest = endpoint(load_or_create_secret_key(&dir).unwrap()).await;
        let (_connection, response) = fixture.join(&guest, "").await;
        assert_hello(response);
        guest.close().await;
        fixture.stop().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn guest_with_new_key_is_refused() {
        let fixture = Fixture::new().await;
        let guest = endpoint(SecretKey::generate()).await;
        let (_connection, response) = fixture.join(&guest, INVITE).await;
        assert_hello(response);
        guest.close().await;
        let replacement = endpoint(SecretKey::generate()).await;
        let (_connection, response) = fixture.join(&replacement, INVITE).await;
        assert_refused(response, "seat_taken");
        replacement.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn stalled_connection_does_not_block_another_guest() {
        let fixture = Fixture::new().await;
        let stalled = endpoint(SecretKey::generate()).await;
        let guest = endpoint(SecretKey::generate()).await;
        let _stalled = stalled
            .connect(fixture.endpoint.addr(), HANDSHAKE_ALPN)
            .await
            .unwrap();
        let (_connection, response) =
            timeout(Duration::from_secs(10), fixture.join(&guest, INVITE))
                .await
                .unwrap();
        assert_hello(response);
        stalled.close().await;
        guest.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn handover_revokes_old_connection_and_admits_new_guest() {
        let fixture = Fixture::new().await;
        let old_guest = endpoint(SecretKey::generate()).await;
        let new_guest = endpoint(SecretKey::generate()).await;
        let (old, response) = fixture.join(&old_guest, INVITE).await;
        assert_hello(response);
        assert!(fixture.host.hand_over(true).is_err());
        assert!(fixture.host.current_connection().is_some());
        let new_invite = fixture.host.hand_over(false).unwrap();
        timeout(Duration::from_secs(10), old.closed())
            .await
            .unwrap();
        assert!(fixture.host.current_connection().is_none());
        let (_connection, response) = fixture.join(&old_guest, INVITE).await;
        assert_refused(response, "bad_invite");
        let (_connection, response) = fixture.join(&new_guest, &new_invite).await;
        assert_hello(response);
        let (_connection, response) = fixture.join(&old_guest, &new_invite).await;
        assert_refused(response, "seat_taken");
        old_guest.close().await;
        new_guest.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn handover_prevents_in_flight_revoked_hello() {
        let fixture = Fixture::new().await;
        let guest = endpoint(SecretKey::generate()).await;
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        *fixture.host.before_reply.lock().unwrap() = Some((entered_tx, resume_rx));
        let connection = guest
            .connect(fixture.endpoint.addr(), HANDSHAKE_ALPN)
            .await
            .unwrap();
        let (mut send, mut recv) = connection.open_bi().await.unwrap();
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &HandshakeMessage::Hello(hello(Role::Guest, INVITE)),
        )
        .unwrap();
        send.write_all(&frame).await.unwrap();
        send.finish().unwrap();
        timeout(Duration::from_secs(10), entered_rx)
            .await
            .unwrap()
            .unwrap();
        fixture.host.hand_over(false).unwrap();
        let _ = resume_tx.send(false);
        let response = timeout(
            Duration::from_secs(10),
            recv.read_to_end(DEFAULT_FRAME_CAP + 4),
        )
        .await
        .unwrap();
        assert!(response.is_err() || response.unwrap().is_empty());
        guest.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn failed_host_hello_does_not_leave_current_connection() {
        let endpoint = endpoint(SecretKey::generate()).await;
        let guest = self::endpoint(SecretKey::generate()).await;
        let mut host_hello = hello(Role::Host, "");
        host_hello.build = "x".repeat(DEFAULT_FRAME_CAP);
        let host = Arc::new(HostAcceptor::new(
            SeatBook::new([0x11; 16]),
            host_hello,
            MatchNeeds {
                setup_version: 1,
                profile_schemas: BTreeSet::new(),
                approval_modes: BTreeSet::new(),
                dice_scheme: None,
            },
            HostLimits {
                max_handshakes: 16,
                handshake_timeout: Duration::from_secs(10),
            },
        ));
        let task = tokio::spawn(host.clone().run(endpoint.clone()));
        let connection = guest
            .connect(endpoint.addr(), HANDSHAKE_ALPN)
            .await
            .unwrap();
        let (mut send, _recv) = connection.open_bi().await.unwrap();
        let mut frame = Vec::new();
        write_frame(
            &mut frame,
            &HandshakeMessage::Hello(hello(Role::Guest, INVITE)),
        )
        .unwrap();
        send.write_all(&frame).await.unwrap();
        send.finish().unwrap();
        timeout(Duration::from_secs(10), connection.closed())
            .await
            .unwrap();
        assert!(host.current_connection().is_none());
        guest.close().await;
        endpoint.close().await;
        task.await.unwrap();
    }

    #[tokio::test]
    async fn failed_rejoin_hello_preserves_old_connection() {
        let fixture = Fixture::new().await;
        let guest = endpoint(SecretKey::generate()).await;
        let (_old, response) = fixture.join(&guest, INVITE).await;
        assert_hello(response);
        let old_id = fixture.host.current_connection().unwrap().stable_id();
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (resume_tx, resume_rx) = tokio::sync::oneshot::channel();
        *fixture.host.before_reply.lock().unwrap() = Some((entered_tx, resume_rx));
        let connection = guest
            .connect(fixture.endpoint.addr(), HANDSHAKE_ALPN)
            .await
            .unwrap();
        let (mut send, _recv) = connection.open_bi().await.unwrap();
        let mut frame = Vec::new();
        write_frame(&mut frame, &HandshakeMessage::Hello(hello(Role::Guest, ""))).unwrap();
        send.write_all(&frame).await.unwrap();
        send.finish().unwrap();
        timeout(Duration::from_secs(10), entered_rx)
            .await
            .unwrap()
            .unwrap();
        resume_tx.send(true).unwrap();
        timeout(Duration::from_secs(10), connection.closed())
            .await
            .unwrap();
        let old = fixture.host.current_connection().unwrap();
        assert_eq!(old.stable_id(), old_id);
        assert!(old.close_reason().is_none());
        guest.close().await;
        fixture.stop().await;
    }

    #[tokio::test]
    async fn refuses_connections_using_another_alpn() {
        let endpoint = Endpoint::builder(presets::Minimal)
            .relay_mode(RelayMode::Disabled)
            .alpns(vec![
                HANDSHAKE_ALPN.to_vec(),
                b"hexgamesim/match/0".to_vec(),
            ])
            .bind()
            .await
            .unwrap();
        let guest = self::endpoint(SecretKey::generate()).await;
        let host = Arc::new(HostAcceptor::new(
            SeatBook::new([0x11; 16]),
            hello(Role::Host, ""),
            MatchNeeds {
                setup_version: 1,
                profile_schemas: BTreeSet::new(),
                approval_modes: BTreeSet::new(),
                dice_scheme: None,
            },
            HostLimits {
                max_handshakes: 16,
                handshake_timeout: Duration::from_secs(10),
            },
        ));
        let task = tokio::spawn(host.clone().run(endpoint.clone()));
        let connection = guest
            .connect(endpoint.addr(), b"hexgamesim/match/0")
            .await
            .unwrap();
        timeout(Duration::from_secs(10), connection.closed())
            .await
            .unwrap();
        assert!(host.seat_book().bound_guest().is_none());
        guest.close().await;
        endpoint.close().await;
        task.await.unwrap();
    }
}

impl HostAcceptor {
    /// A snapshot suitable for saving with the match.
    pub fn seat_book(&self) -> SeatBook {
        self.state.lock().unwrap().book.clone()
    }

    pub fn current_connection(&self) -> Option<Connection> {
        self.state.lock().unwrap().connection.clone()
    }

    /// Rotate the invite and revoke the previous connection atomically.
    pub fn hand_over(&self, roll_pending: bool) -> Result<String, String> {
        let mut state = self.state.lock().unwrap();
        let invite = state.book.hand_over(roll_pending)?;
        if let Some(pending) = state.pending.take() {
            pending.close(0u32.into(), b"seat handed over");
        }
        if let Some(old) = state.connection.take() {
            old.close(0u32.into(), b"seat handed over");
        }
        Ok(invite)
    }

    /// Accept until the endpoint is closed. Each connection is handled
    /// independently, so a failed or stalled peer cannot stop the listener.
    pub async fn run(self: Arc<Self>, endpoint: Endpoint) {
        while let Some(incoming) = endpoint.accept().await {
            let Ok(permit) = self.permits.clone().try_acquire_owned() else {
                drop(incoming);
                continue;
            };
            let this = self.clone();
            tokio::spawn(async move {
                let _permit = permit;
                let connected = timeout(this.handshake_timeout, async {
                    if let Ok(connecting) = incoming.accept()
                        && let Ok(connection) = connecting.await
                    {
                        Some(connection)
                    } else {
                        None
                    }
                })
                .await;
                if let Ok(Some(connection)) = connected {
                    if !matches!(
                        timeout(this.handshake_timeout, this.handshake(&connection)).await,
                        Ok(Ok(()))
                    ) {
                        this.discard_connection(&connection);
                    }
                }
            });
        }
    }

    fn discard_connection(&self, connection: &Connection) {
        let mut state = self.state.lock().unwrap();
        if state
            .pending
            .as_ref()
            .is_some_and(|current| current.stable_id() == connection.stable_id())
        {
            state.pending = None;
        }
        connection.close(0u32.into(), b"handshake failed");
    }

    async fn handshake(&self, connection: &Connection) -> Result<(), ()> {
        if connection.alpn() != HANDSHAKE_ALPN {
            return Err(());
        }
        let (mut send, mut recv) = connection.accept_bi().await.map_err(|_| ())?;
        let mut prefix = [0u8; 4];
        recv.read_exact(&mut prefix).await.map_err(|_| ())?;
        let len = u32::from_be_bytes(prefix) as usize;
        if len > DEFAULT_FRAME_CAP {
            return Err(());
        }
        let mut frame = Vec::with_capacity(len + 4);
        frame.extend_from_slice(&prefix);
        frame.resize(len + 4, 0);
        recv.read_exact(&mut frame[4..]).await.map_err(|_| ())?;
        let HandshakeMessage::Hello(guest) = read_frame(&mut Cursor::new(frame)).map_err(|_| ())?
        else {
            return Err(());
        };
        if guest.role != Role::Guest || self.hello.role != Role::Host {
            return Err(());
        }
        let remote_id = connection.remote_id().to_string();
        let refusal = {
            let mut state = self.state.lock().unwrap();
            let refusal = match decide(&self.hello, &guest, &self.needs) {
                Err(refusal) => Some(refusal),
                Ok(_) => match state.book.admit(&remote_id, &guest.invite) {
                    Admission::Bind | Admission::Rejoin => {
                        if let Some(pending) = state.pending.replace(connection.clone()) {
                            pending.close(0u32.into(), b"superseded");
                        }
                        None
                    }
                    Admission::Refuse("bad_invite") => {
                        Some(RefusedJoin::bad_invite(&self.hello, &guest))
                    }
                    Admission::Refuse("seat_taken") => {
                        Some(RefusedJoin::seat_taken(&self.hello, &guest))
                    }
                    Admission::Refuse(_) => return Err(()),
                },
            };
            if refusal.is_some() {
                let now = Instant::now();
                if !state.limiter.allow(&remote_id, now) {
                    return Err(());
                }
                state.limiter.record_refusal(&remote_id, now);
            }
            refusal
        };
        let response = match refusal {
            Some(refusal) => HandshakeMessage::RefusedJoin(refusal),
            None => HandshakeMessage::Hello(self.hello.clone()),
        };
        let is_refusal = matches!(response, HandshakeMessage::RefusedJoin(_));
        #[cfg(test)]
        {
            let pause = self.before_reply.lock().unwrap().take();
            if let Some((started, resume)) = pause {
                let _ = started.send(());
                if resume.await.map_err(|_| ())? {
                    send.reset(0u32.into()).map_err(|_| ())?;
                }
            }
        }
        if !is_refusal && !self.is_pending(connection) {
            return Err(());
        }
        let mut frame = Vec::new();
        write_frame(&mut frame, &response).map_err(|_| ())?;
        send.write_all(&frame).await.map_err(|_| ())?;
        if !is_refusal && !self.is_pending(connection) {
            return Err(());
        }
        send.finish().map_err(|_| ())?;
        if is_refusal {
            // FIN and all response bytes must be acknowledged before closing
            // the connection, otherwise QUIC can discard the refusal.
            let _ = send.stopped().await;
            connection.close(0u32.into(), b"refused");
        } else {
            let mut state = self.state.lock().unwrap();
            if !state
                .pending
                .as_ref()
                .is_some_and(|pending| pending.stable_id() == connection.stable_id())
            {
                return Err(());
            }
            state.pending = None;
            if let Some(old) = state.connection.replace(connection.clone()) {
                old.close(0u32.into(), b"replaced");
            }
        }
        Ok(())
    }

    fn is_pending(&self, connection: &Connection) -> bool {
        self.state
            .lock()
            .unwrap()
            .pending
            .as_ref()
            .is_some_and(|current| current.stable_id() == connection.stable_id())
    }
}
