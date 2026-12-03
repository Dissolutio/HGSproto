use std::collections::{HashMap, VecDeque};
use std::fs::{self, OpenOptions};
use std::io::{self, Read, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use iroh::SecretKey;
use serde::{Deserialize, Serialize};

use crate::handshake::parse_ticket_generation;

pub mod host;

const INVALID_TICKET: &str = "This invite is invalid.";
const HANDOVER_PENDING: &str = "Seat 2 can be handed over after the pending attack is resolved, which needs the original player.";
const WINDOW: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Admission {
    Bind,
    Rejoin,
    Refuse(&'static str),
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
pub struct SeatHandover {
    pub old: Option<String>,
    pub new: Option<String>,
}

#[derive(Clone, Deserialize, Serialize)]
pub struct SeatBook {
    #[serde(with = "invite_serde")]
    invite_secret: [u8; 16],
    p2: Option<String>,
    invite_spent: bool,
    handovers: Vec<SeatHandover>,
}

pub type NewInvite = String;

impl SeatBook {
    pub fn new(invite_secret: [u8; 16]) -> Self {
        Self {
            invite_secret,
            p2: None,
            invite_spent: false,
            handovers: Vec::new(),
        }
    }

    pub fn bound_guest(&self) -> Option<&str> {
        self.p2.as_deref()
    }

    pub fn handover_entries(&self) -> &[SeatHandover] {
        &self.handovers
    }

    pub fn admit(&mut self, endpoint_id: &str, invite: &str) -> Admission {
        if let Some(bound) = &self.p2 {
            return if bound == endpoint_id {
                Admission::Rejoin
            } else {
                Admission::Refuse("seat_taken")
            };
        }
        if self.invite_spent {
            return Admission::Refuse("seat_taken");
        }
        let Some(candidate) = decode_invite(invite) else {
            return Admission::Refuse("bad_invite");
        };
        if !secrets_equal(&self.invite_secret, &candidate) {
            return Admission::Refuse("bad_invite");
        }
        self.p2 = Some(endpoint_id.to_owned());
        self.invite_spent = true;
        for entry in self
            .handovers
            .iter_mut()
            .filter(|entry| entry.new.is_none())
        {
            entry.new = Some(endpoint_id.to_owned());
        }
        Admission::Bind
    }

    pub fn hand_over(&mut self, roll_pending: bool) -> Result<NewInvite, String> {
        if roll_pending {
            return Err(HANDOVER_PENDING.into());
        }
        self.handovers.push(SeatHandover {
            old: self.p2.take(),
            new: None,
        });
        self.invite_secret = generate_invite();
        self.invite_spent = false;
        Ok(encode_invite(&self.invite_secret))
    }
}

pub fn generate_invite() -> [u8; 16] {
    let bytes = SecretKey::generate().to_bytes();
    let mut invite = [0; 16];
    invite.copy_from_slice(&bytes[..16]);
    invite
}

pub fn encode_invite(invite: &[u8; 16]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut result = String::with_capacity(32);
    for &byte in invite {
        result.push(HEX[(byte >> 4) as usize] as char);
        result.push(HEX[(byte & 15) as usize] as char);
    }
    result
}

pub fn decode_invite(text: &str) -> Option<[u8; 16]> {
    fn nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            _ => None,
        }
    }
    let bytes = text.as_bytes();
    if bytes.len() != 32 {
        return None;
    }
    let mut decoded = [0; 16];
    for (index, out) in decoded.iter_mut().enumerate() {
        *out = nibble(bytes[index * 2])? << 4 | nibble(bytes[index * 2 + 1])?;
    }
    Some(decoded)
}

/// Compares every byte without an early exit; this is best effort, not a
/// guarantee of constant-time execution by the compiler or hardware.
pub fn secrets_equal(expected: &[u8; 16], candidate: &[u8; 16]) -> bool {
    let mut difference = 0u8;
    for i in 0..16 {
        difference |= expected[i] ^ candidate[i];
    }
    std::hint::black_box(difference) == 0
}

mod invite_serde {
    use super::{decode_invite, encode_invite};
    use serde::{Deserialize, Deserializer, Serializer, de::Error};

    pub fn serialize<S: Serializer>(secret: &[u8; 16], serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(&encode_invite(secret))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<[u8; 16], D::Error> {
        let value = String::deserialize(deserializer)?;
        decode_invite(&value).ok_or_else(|| D::Error::custom("invalid invite secret"))
    }
}

#[derive(Clone, PartialEq, Eq)]
pub struct Ticket {
    pub host_endpoint_id: String,
    pub match_id: String,
    pub invite_secret: [u8; 16],
}

impl Ticket {
    pub fn new(host_endpoint_id: &str, match_id: &str, invite_secret: [u8; 16]) -> Self {
        Self {
            host_endpoint_id: host_endpoint_id.to_owned(),
            match_id: match_id.to_owned(),
            invite_secret,
        }
    }

    pub fn parse(text: &str) -> Result<Self, String> {
        let rest = parse_ticket_generation(text)?;
        let (host, rest) = rest.split_once('@').ok_or(INVALID_TICKET)?;
        let (match_id, secret) = rest.split_once('#').ok_or(INVALID_TICKET)?;
        if host.is_empty()
            || match_id.is_empty()
            || host.contains(['@', '#'])
            || match_id.contains(['@', '#'])
        {
            return Err(INVALID_TICKET.into());
        }
        let invite_secret = decode_invite(secret).ok_or(INVALID_TICKET)?;
        Ok(Self::new(host, match_id, invite_secret))
    }

    pub fn encode(&self) -> String {
        format!(
            "hgs2:{}@{}#{}",
            self.host_endpoint_id,
            self.match_id,
            encode_invite(&self.invite_secret)
        )
    }
}

pub fn format_ticket(host_id: &str, match_id: &str, secret: &str) -> String {
    format!("hgs2:{host_id}@{match_id}#{secret}")
}

pub fn parse_ticket(text: &str) -> Result<Ticket, String> {
    Ticket::parse(text)
}

#[derive(Default)]
pub struct JoinRateLimiter {
    per_endpoint: HashMap<String, VecDeque<Instant>>,
    total: VecDeque<Instant>,
}

impl JoinRateLimiter {
    fn prune(&mut self, now: Instant) {
        fn prune_queue(queue: &mut VecDeque<Instant>, now: Instant) {
            while queue.front().is_some_and(|then| {
                now.checked_duration_since(*then)
                    .is_some_and(|elapsed| elapsed >= WINDOW)
            }) {
                queue.pop_front();
            }
        }
        prune_queue(&mut self.total, now);
        self.per_endpoint.retain(|_, queue| {
            prune_queue(queue, now);
            !queue.is_empty()
        });
    }

    pub fn allow(&mut self, endpoint_id: &str, now: Instant) -> bool {
        self.prune(now);
        self.total.len() < 30
            && self
                .per_endpoint
                .get(endpoint_id)
                .is_none_or(|attempts| attempts.len() < 5)
    }

    pub fn record_refusal(&mut self, endpoint_id: &str, now: Instant) {
        self.prune(now);
        self.total.push_back(now);
        self.per_endpoint
            .entry(endpoint_id.to_owned())
            .or_default()
            .push_back(now);
    }
}

/// Loads or creates the per-match key. Owner-only permissions are enforced on
/// Unix; protection on other platforms is best effort.
pub fn load_or_create_secret_key(dir: &Path) -> Result<SecretKey, String> {
    load_or_create_key_file(&dir.join("iroh.key"))
        .map_err(|error| format!("Could not load or create the match key: {error}"))
}

fn load_or_create_key_file(path: &Path) -> io::Result<SecretKey> {
    match fs::symlink_metadata(path) {
        Ok(_) => return read_key_file(path),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }

    let key = SecretKey::generate();
    let staging_name = format!(".iroh-key-{}", SecretKey::generate().public());
    let staging_path = path.with_file_name(staging_name);
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&staging_path)?;
    let result = (|| {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(&key.to_bytes())?;
        file.sync_all()?;
        match fs::hard_link(&staging_path, path) {
            Ok(()) => Ok(key),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => read_key_file(path),
            Err(error) => Err(error),
        }
    })();
    drop(file);
    fs::remove_file(staging_path)?;
    result
}

fn read_key_file(path: &Path) -> io::Result<SecretKey> {
    let before = fs::symlink_metadata(path)?;
    if !before.file_type().is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid key file",
        ));
    }
    let mut file = OpenOptions::new().read(true).open(path)?;
    let opened = file.metadata()?;
    if !opened.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid key file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        if before.dev() != opened.dev() || before.ino() != opened.ino() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "key file changed while opening",
            ));
        }
        file.set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    let mut bytes = [0; 33];
    let mut length = 0;
    while length < bytes.len() {
        let count = file.read(&mut bytes[length..])?;
        if count == 0 {
            break;
        }
        length += count;
    }
    if length != 32 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid key file",
        ));
    }
    let mut key_bytes = [0; 32];
    key_bytes.copy_from_slice(&bytes[..32]);
    Ok(SecretKey::from_bytes(&key_bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static NEXT_DIRECTORY: AtomicUsize = AtomicUsize::new(0);

    struct TestDirectory(PathBuf);

    impl TestDirectory {
        fn new() -> Self {
            let path = PathBuf::from(format!(
                "seat-tests-{}-{}",
                std::process::id(),
                NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed)
            ));
            fs::create_dir(&path).unwrap();
            Self(path)
        }

        fn key_path(&self) -> PathBuf {
            self.0.join("iroh.key")
        }
    }

    impl Drop for TestDirectory {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }

    #[test]
    fn invite_comparison_checks_first_last_and_all_bytes() {
        let expected = [0x42; 16];
        assert!(secrets_equal(&expected, &expected));
        let mut candidate = expected;
        candidate[0] ^= 1;
        assert!(!secrets_equal(&expected, &candidate));
        candidate = expected;
        candidate[15] ^= 1;
        assert!(!secrets_equal(&expected, &candidate));
        candidate = [0x43; 16];
        assert!(!secrets_equal(&expected, &candidate));
        for i in 0..16 {
            candidate = expected;
            candidate[i] ^= 1;
            assert!(!secrets_equal(&expected, &candidate));
        }
    }

    #[test]
    fn invite_encoding_is_strict_lowercase_hex() {
        let secret = [0xab; 16];
        assert_eq!(decode_invite(&encode_invite(&secret)), Some(secret));
        assert_eq!(decode_invite("ABABABABABABABABABABABABABABABAB"), None);
        assert_eq!(decode_invite("abab"), None);
        assert_eq!(decode_invite("abababababababababababababababag"), None);
        assert_eq!(decode_invite("éééééééééééééééé"), None);
    }

    #[test]
    fn seat_binding_rejoin_refusal_and_round_trip() {
        let secret = [7; 16];
        let invite = encode_invite(&secret);
        let mut book = SeatBook::new(secret);
        assert_eq!(book.admit("guest", ""), Admission::Refuse("bad_invite"));
        assert_eq!(
            book.admit("guest", &encode_invite(&[8; 16])),
            Admission::Refuse("bad_invite")
        );
        assert_eq!(book.bound_guest(), None);
        assert_eq!(book.admit("guest", &invite), Admission::Bind);
        assert_eq!(book.bound_guest(), Some("guest"));
        assert_eq!(book.admit("guest", ""), Admission::Rejoin);
        assert_eq!(
            book.admit("intruder", &invite),
            Admission::Refuse("seat_taken")
        );
        let serialized = serde_json::to_string(&book).unwrap();
        let value: serde_json::Value = serde_json::from_str(&serialized).unwrap();
        assert_eq!(value["invite_secret"], invite);
        assert_eq!(value["invite_spent"], true);
        let mut restored: SeatBook = serde_json::from_str(&serialized).unwrap();
        assert_eq!(restored.admit("guest", ""), Admission::Rejoin);
        assert_eq!(
            restored.admit("intruder", &invite),
            Admission::Refuse("seat_taken")
        );
    }

    #[test]
    fn handover_requires_no_pending_roll_and_records_replacement() {
        let mut book = SeatBook::new([1; 16]);
        let first = encode_invite(&[1; 16]);
        assert_eq!(book.admit("old", &first), Admission::Bind);
        assert_eq!(book.hand_over(true), Err(HANDOVER_PENDING.into()));
        assert_eq!(book.admit("old", ""), Admission::Rejoin);
        assert!(book.handover_entries().is_empty());
        let second = book.hand_over(false).unwrap();
        assert_eq!(
            book.handover_entries(),
            &[SeatHandover {
                old: Some("old".into()),
                new: None
            }]
        );
        assert_eq!(book.admit("old", &first), Admission::Refuse("bad_invite"));
        assert_eq!(book.admit("new", &first), Admission::Refuse("bad_invite"));
        let saved = serde_json::to_string(&book).unwrap();
        let mut book: SeatBook = serde_json::from_str(&saved).unwrap();
        assert_eq!(book.admit("new", &second), Admission::Bind);
        assert_eq!(
            book.handover_entries(),
            &[SeatHandover {
                old: Some("old".into()),
                new: Some("new".into())
            }]
        );
        assert_eq!(book.admit("old", &second), Admission::Refuse("seat_taken"));
    }

    #[test]
    fn repeated_handover_preserves_pending_history() {
        let mut book = SeatBook::new([1; 16]);
        assert_eq!(book.admit("old", &encode_invite(&[1; 16])), Admission::Bind);
        let revoked = book.hand_over(false).unwrap();
        let current = book.hand_over(false).unwrap();
        assert_eq!(book.handover_entries().len(), 2);
        assert_eq!(book.admit("new", &revoked), Admission::Refuse("bad_invite"));
        assert_eq!(book.admit("new", &current), Admission::Bind);
        assert_eq!(book.handover_entries()[0].old.as_deref(), Some("old"));
        assert!(
            book.handover_entries()
                .iter()
                .all(|entry| entry.new.as_deref() == Some("new"))
        );
    }

    #[test]
    fn ticket_parse_validates_structure_and_generation() {
        let ticket = Ticket::new("endpoint", "match", [0xab; 16]);
        let text = format_ticket("endpoint", "match", &encode_invite(&[0xab; 16]));
        assert_eq!(text, ticket.encode());
        assert!(parse_ticket(&text).is_ok_and(|parsed| parsed == ticket));
        for invalid in [
            "hgs2:@match#abababababababababababababababab",
            "hgs2:endpoint@#abababababababababababababababab",
            "hgs2:endpoint@match",
            "hgs2:endpoint@match#abcd",
            "hgs2:endpoint@match#ABABABABABABABABABABABABABABABAB",
            "hgs2:endpoint@match@extra#abababababababababababababababab",
            "hgs2:endpoint@match#abababababababababababababababab#extra",
        ] {
            assert_eq!(
                Ticket::parse(invalid).err().as_deref(),
                Some(INVALID_TICKET)
            );
        }
        assert_eq!(
            Ticket::parse("endpoint@match").err(),
            parse_ticket_generation("endpoint@match").err()
        );
        assert_eq!(
            Ticket::parse("hgs3:endpoint@match#secret").err(),
            parse_ticket_generation("hgs3:endpoint@match#secret").err()
        );
    }

    #[test]
    fn refusal_limits_apply_per_endpoint_and_globally() {
        let start = Instant::now();
        let mut limiter = JoinRateLimiter::default();
        for _ in 0..5 {
            assert!(limiter.allow("one", start));
            limiter.record_refusal("one", start);
        }
        assert!(!limiter.allow("one", start));
        assert!(limiter.allow("two", start));
        for i in 0..25 {
            let endpoint = format!("other-{i}");
            assert!(limiter.allow(&endpoint, start));
            limiter.record_refusal(&endpoint, start);
        }
        assert!(!limiter.allow("fresh", start + Duration::from_secs(59)));
        assert!(limiter.allow("one", start + Duration::from_secs(60)));
        assert!(limiter.allow("fresh", start + Duration::from_secs(60)));
    }

    #[test]
    fn rate_limit_expires_individual_refusals() {
        let start = Instant::now();
        let mut limiter = JoinRateLimiter::default();
        for second in 0..5 {
            limiter.record_refusal("one", start + Duration::from_secs(second));
        }
        assert!(!limiter.allow("one", start + Duration::from_secs(59)));
        assert!(limiter.allow("one", start + Duration::from_secs(60)));
        limiter.record_refusal("one", start + Duration::from_secs(60));
        assert!(!limiter.allow("one", start + Duration::from_secs(60)));
        assert!(limiter.allow("one", start + Duration::from_secs(61)));
    }

    #[test]
    fn stored_key_is_reused_and_corruption_is_never_replaced() {
        let directory = TestDirectory::new();
        let path = directory.key_path();
        let original = load_or_create_secret_key(&directory.0).unwrap();
        let restored = load_or_create_secret_key(&directory.0).unwrap();
        assert_eq!(original.public(), restored.public());
        assert_ne!(original.public(), SecretKey::generate().public());
        fs::write(&path, b"corrupt").unwrap();
        assert!(load_or_create_secret_key(&directory.0).is_err());
        assert_eq!(fs::read(&path).unwrap(), b"corrupt");
        fs::write(&path, [1u8; 33]).unwrap();
        assert!(load_or_create_secret_key(&directory.0).is_err());
        assert_eq!(fs::read(&path).unwrap(), [1u8; 33]);
    }

    #[test]
    fn simultaneous_key_creators_share_one_complete_key() {
        let directory = TestDirectory::new();
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(8));
        let threads: Vec<_> = (0..8)
            .map(|_| {
                let path = directory.0.clone();
                let barrier = barrier.clone();
                std::thread::spawn(move || {
                    barrier.wait();
                    load_or_create_secret_key(&path).unwrap().public()
                })
            })
            .collect();
        let keys: Vec<_> = threads
            .into_iter()
            .map(|thread| thread.join().unwrap())
            .collect();
        assert!(keys.iter().all(|key| *key == keys[0]));
        assert_eq!(fs::read_dir(&directory.0).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn key_file_permissions_and_symlinks() {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let directory = TestDirectory::new();
        let path = directory.key_path();
        load_or_create_secret_key(&directory.0).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        load_or_create_secret_key(&directory.0).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        fs::remove_file(&path).unwrap();
        symlink("missing", &path).unwrap();
        assert!(load_or_create_secret_key(&directory.0).is_err());
    }
}
