#![allow(dead_code)]

//! Deterministic OpenSSH/FIDO approval support for Unix integration tests.
//!
//! The signer is deliberately implemented in the integration-test executable,
//! never in production code. [`TestApprovalSigner`] writes an executable
//! `ssh-keygen -Y sign` adapter which re-executes one crate-root test named
//! `approval_signer_process`; that test should call
//! [`run_signer_process_if_requested`].

use std::{
    collections::BTreeMap,
    env,
    ffi::{OsStr, OsString},
    fs::{self, OpenOptions},
    io::{self, Write as _},
    os::unix::{
        ffi::{OsStrExt as _, OsStringExt as _},
        fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _},
    },
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::{Duration, Instant},
};

use ed25519_dalek::{Signer as _, SigningKey};
use sha2::{Digest as _, Sha256};
use ssh_key::{
    Algorithm, HashAlg, LineEnding, PublicKey, Signature, SshSig,
    public::{Ed25519PublicKey, KeyData, SkEd25519},
};

pub const SK_APPLICATION: &str = "ssh:rem-human-approval-v1";
pub const USER_PRESENCE_FLAG: u8 = 0x01;
pub const USER_VERIFICATION_FLAG: u8 = 0x04;
pub const REQUIRED_SK_FLAGS: u8 = USER_PRESENCE_FLAG | USER_VERIFICATION_FLAG;
pub const SIGNER_PROCESS_TEST_NAME: &str = "approval_signer_process";

const PRIMARY_FIXTURE_DIRECTORY: &str = ".rem-test-approval-signer";
const SECONDARY_FIXTURE_DIRECTORY: &str = ".rem-test-approval-signer-secondary";
const FIXTURE_VERSION: &str = "rem-test-approval-signer-v1";
const DEFAULT_COUNTER: u32 = 7;
const DEFAULT_TIMEOUT_SECONDS: u64 = 5;
const SIGNER_FAILURE_EXIT: i32 = 86;
const POLL_INTERVAL: Duration = Duration::from_millis(10);

const PROCESS_ENV: &str = "REM_TEST_APPROVAL_SIGNER_PROCESS";
const CHALLENGE_ENV: &str = "REM_TEST_APPROVAL_CHALLENGE";
const NAMESPACE_ENV: &str = "REM_TEST_APPROVAL_NAMESPACE";
const HASH_ALG_ENV: &str = "REM_TEST_APPROVAL_HASH_ALG";
const KEY_LOCATOR_ENV: &str = "REM_TEST_APPROVAL_KEY_LOCATOR";
const PROVIDER_ENV: &str = "REM_TEST_APPROVAL_SK_PROVIDER";
const READY_ENV: &str = "REM_TEST_APPROVAL_READY";
const RELEASE_ENV: &str = "REM_TEST_APPROVAL_RELEASE";
const REPLAY_ENV: &str = "REM_TEST_APPROVAL_REPLAY_SIGNATURE";

const PRIMARY_SEED: [u8; 32] = [0x19; 32];
const WRONG_KEY_SEED: [u8; 32] = [0xa7; 32];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalSignerIdentity {
    Primary,
    Secondary,
}

impl ApprovalSignerIdentity {
    fn as_control_value(self) -> &'static str {
        match self {
            Self::Primary => "primary",
            Self::Secondary => "secondary",
        }
    }

    fn from_control_value(value: &str) -> Result<Self, String> {
        match value {
            "primary" => Ok(Self::Primary),
            "secondary" => Ok(Self::Secondary),
            _ => Err(format!("unknown approval signer identity {value:?}")),
        }
    }

    fn fixture_directory(self) -> &'static str {
        match self {
            Self::Primary => PRIMARY_FIXTURE_DIRECTORY,
            Self::Secondary => SECONDARY_FIXTURE_DIRECTORY,
        }
    }

    fn seed(self) -> &'static [u8; 32] {
        match self {
            Self::Primary => &PRIMARY_SEED,
            Self::Secondary => &WRONG_KEY_SEED,
        }
    }

    fn other(self) -> Self {
        match self {
            Self::Primary => Self::Secondary,
            Self::Secondary => Self::Primary,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ApprovalSignerMode {
    Success,
    MissingUserPresence,
    MissingUserVerification,
    WrongKey,
    WrongMessage,
    Malformed,
    NonzeroAfterOutput,
    HangUntilReleased,
    Replay,
}

pub type SignerMode = ApprovalSignerMode;

impl ApprovalSignerMode {
    fn as_control_value(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::MissingUserPresence => "missing-up",
            Self::MissingUserVerification => "missing-uv",
            Self::WrongKey => "wrong-key",
            Self::WrongMessage => "wrong-message",
            Self::Malformed => "malformed",
            Self::NonzeroAfterOutput => "nonzero-after-output",
            Self::HangUntilReleased => "hang-ready-release",
            Self::Replay => "replay",
        }
    }

    fn from_control_value(value: &str) -> Result<Self, String> {
        match value {
            "success" => Ok(Self::Success),
            "missing-up" => Ok(Self::MissingUserPresence),
            "missing-uv" => Ok(Self::MissingUserVerification),
            "wrong-key" => Ok(Self::WrongKey),
            "wrong-message" => Ok(Self::WrongMessage),
            "malformed" => Ok(Self::Malformed),
            "nonzero-after-output" => Ok(Self::NonzeroAfterOutput),
            "hang-ready-release" => Ok(Self::HangUntilReleased),
            "replay" => Ok(Self::Replay),
            _ => Err(format!("unknown approval signer fixture mode {value:?}")),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct FixtureControl {
    identity: ApprovalSignerIdentity,
    mode: ApprovalSignerMode,
    flags: u8,
    counter: u32,
}

impl Default for FixtureControl {
    fn default() -> Self {
        Self {
            identity: ApprovalSignerIdentity::Primary,
            mode: ApprovalSignerMode::Success,
            flags: REQUIRED_SK_FLAGS,
            counter: DEFAULT_COUNTER,
        }
    }
}

impl FixtureControl {
    fn encode(self) -> String {
        format!(
            "fixture={FIXTURE_VERSION}\nidentity={}\nmode={}\nflags={}\ncounter={}\n",
            self.identity.as_control_value(),
            self.mode.as_control_value(),
            self.flags,
            self.counter
        )
    }

    fn parse(raw: &str) -> Result<Self, String> {
        let mut fixture = None;
        let mut identity = None;
        let mut mode = None;
        let mut flags = None;
        let mut counter = None;

        for line in raw.lines() {
            let (key, value) = line
                .split_once('=')
                .ok_or_else(|| format!("invalid signer key-locator line {line:?}"))?;
            let slot_was_empty = match key {
                "fixture" => fixture.replace(value).is_none(),
                "identity" => identity.replace(value).is_none(),
                "mode" => mode.replace(value).is_none(),
                "flags" => flags.replace(value).is_none(),
                "counter" => counter.replace(value).is_none(),
                _ => return Err(format!("unknown signer key-locator field {key:?}")),
            };
            if !slot_was_empty {
                return Err(format!("duplicate signer key-locator field {key:?}"));
            }
        }

        if fixture != Some(FIXTURE_VERSION) {
            return Err("signer key-locator has the wrong fixture marker".to_string());
        }
        Ok(Self {
            identity: ApprovalSignerIdentity::from_control_value(
                identity.ok_or_else(|| "signer key-locator is missing identity".to_string())?,
            )?,
            mode: ApprovalSignerMode::from_control_value(
                mode.ok_or_else(|| "signer key-locator is missing mode".to_string())?,
            )?,
            flags: flags
                .ok_or_else(|| "signer key-locator is missing flags".to_string())?
                .parse()
                .map_err(|_| "signer key-locator flags are not a u8".to_string())?,
            counter: counter
                .ok_or_else(|| "signer key-locator is missing counter".to_string())?
                .parse()
                .map_err(|_| "signer key-locator counter is not a u32".to_string())?,
        })
    }
}

/// Idempotent, path-backed signer fixture.
///
/// `ensure_in` may be called repeatedly for the same project root. It opens the
/// same fixture without resetting its mode, counters, replay data, or log, so a
/// `TempProject` can reconstruct this value in each argv helper.
#[derive(Clone, Debug)]
pub struct TestApprovalSigner {
    identity: ApprovalSignerIdentity,
    root: PathBuf,
    wrapper: PathBuf,
    public_key: PathBuf,
    key_locator: PathBuf,
    invocation_log: PathBuf,
    ready: PathBuf,
    release: PathBuf,
    replay_signature: PathBuf,
}

impl TestApprovalSigner {
    pub fn new_in(base: impl AsRef<Path>) -> Self {
        Self::ensure_in(base)
    }

    pub fn ensure_in(base: impl AsRef<Path>) -> Self {
        Self::ensure_identity_in(base, ApprovalSignerIdentity::Primary)
    }

    pub fn ensure_secondary_in(base: impl AsRef<Path>) -> Self {
        Self::ensure_identity_in(base, ApprovalSignerIdentity::Secondary)
    }

    fn ensure_identity_in(base: impl AsRef<Path>, identity: ApprovalSignerIdentity) -> Self {
        let base = fs::canonicalize(base.as_ref()).unwrap_or_else(|error| {
            panic!(
                "failed to resolve approval signer fixture base {}: {error}",
                base.as_ref().display()
            )
        });
        let root = base.join(identity.fixture_directory());
        match fs::create_dir(&root) {
            Ok(()) => set_mode_exact(&root, 0o700),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
                assert_private_directory(&root, "approval signer fixture")
            }
            Err(error) => panic!(
                "failed to create approval signer fixture {}: {error}",
                root.display()
            ),
        }

        let fixture = Self {
            identity,
            wrapper: root.join("ssh-keygen-test-wrapper"),
            public_key: root.join("human-approval-sk.pub"),
            key_locator: root.join("human-approval-sk.locator"),
            invocation_log: root.join("invocations.bin"),
            ready: root.join("signer.ready"),
            release: root.join("signer.release"),
            replay_signature: root.join("replay.sig"),
            root,
        };
        fixture.initialize_or_validate();
        fixture
    }

    fn initialize_or_validate(&self) {
        let public_key = canonical_public_key(self.identity.seed())
            .to_openssh()
            .expect("test SK public key should encode");
        let public_key = format!("{public_key}\n");
        ensure_exact_file(&self.public_key, public_key.as_bytes(), 0o600);

        let wrapper = self.wrapper_script();
        ensure_exact_file(&self.wrapper, wrapper.as_bytes(), 0o700);

        if self.key_locator.exists() {
            assert_private_regular(&self.key_locator, "approval signer key locator");
            let raw = fs::read_to_string(&self.key_locator).unwrap_or_else(|error| {
                panic!(
                    "failed to read signer key locator {}: {error}",
                    self.key_locator.display()
                )
            });
            let control = FixtureControl::parse(&raw).unwrap_or_else(|error| panic!("{error}"));
            assert_eq!(
                control.identity, self.identity,
                "signer key locator identity does not match its fixture directory"
            );
        } else {
            let control = FixtureControl {
                identity: self.identity,
                ..FixtureControl::default()
            };
            write_new_private(&self.key_locator, control.encode().as_bytes(), 0o600);
        }

        if self.invocation_log.exists() {
            assert_private_regular(&self.invocation_log, "approval signer invocation log");
        } else {
            write_new_private(&self.invocation_log, &[], 0o600);
        }
    }

    fn wrapper_script(&self) -> String {
        let test_executable = env::current_exe().unwrap_or_else(|error| {
            panic!("failed to locate integration-test executable: {error}")
        });
        let base = self
            .root
            .parent()
            .expect("approval signer fixture has a project root");
        let primary_locator = base
            .join(PRIMARY_FIXTURE_DIRECTORY)
            .join("human-approval-sk.locator");
        let secondary_locator = base
            .join(SECONDARY_FIXTURE_DIRECTORY)
            .join("human-approval-sk.locator");
        format!(
            r#"#!/bin/sh
set -eu

log={log}
{{
    printf 'BEGIN\000'
    for argument in "$@"; do
        printf 'ARG\000%s\000' "$argument"
    done
    printf 'END\000'
}} >> "$log"

operation=
key=
namespace=
hash_alg=sha512
provider=
challenge=

while [ "$#" -gt 0 ]; do
    case "$1" in
        -Y)
            [ "$#" -ge 2 ] || exit 64
            [ -z "$operation" ] || exit 64
            operation=$2
            shift 2
            ;;
        -f)
            [ "$#" -ge 2 ] || exit 64
            [ -z "$key" ] || exit 64
            key=$2
            shift 2
            ;;
        -n)
            [ "$#" -ge 2 ] || exit 64
            [ -z "$namespace" ] || exit 64
            namespace=$2
            shift 2
            ;;
        -O)
            [ "$#" -ge 2 ] || exit 64
            case "$2" in
                hashalg=sha256) hash_alg=sha256 ;;
                hashalg=sha512) hash_alg=sha512 ;;
                *) exit 64 ;;
            esac
            shift 2
            ;;
        -w)
            [ "$#" -ge 2 ] || exit 64
            [ -z "$provider" ] || exit 64
            provider=$2
            shift 2
            ;;
        --)
            shift
            [ "$#" -eq 1 ] || exit 64
            challenge=$1
            shift
            ;;
        -*) exit 64 ;;
        *)
            [ -z "$challenge" ] || exit 64
            challenge=$1
            shift
            ;;
    esac
done

[ "$operation" = sign ] || exit 64
case "$key" in
    {primary_locator}|{secondary_locator}) ;;
    *) exit 65 ;;
esac
[ -n "$namespace" ] || exit 64
[ -n "$challenge" ] || exit 64
[ -f "$challenge" ] || exit 66

export {process_env}=1
export {challenge_env}="$challenge"
export {namespace_env}="$namespace"
export {hash_env}="$hash_alg"
export {key_env}="$key"
export {provider_env}="$provider"
export {ready_env}={ready}
export {release_env}={release}
export {replay_env}={replay}

exec {test_executable} --exact {test_name} --nocapture
"#,
            log = shell_quote(&self.invocation_log),
            primary_locator = shell_quote(&primary_locator),
            secondary_locator = shell_quote(&secondary_locator),
            ready = shell_quote(&self.ready),
            release = shell_quote(&self.release),
            replay = shell_quote(&self.replay_signature),
            test_executable = shell_quote(&test_executable),
            test_name = shell_quote(OsStr::new(SIGNER_PROCESS_TEST_NAME)),
            process_env = PROCESS_ENV,
            challenge_env = CHALLENGE_ENV,
            namespace_env = NAMESPACE_ENV,
            hash_env = HASH_ALG_ENV,
            key_env = KEY_LOCATOR_ENV,
            provider_env = PROVIDER_ENV,
            ready_env = READY_ENV,
            release_env = RELEASE_ENV,
            replay_env = REPLAY_ENV,
        )
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn identity(&self) -> ApprovalSignerIdentity {
        self.identity
    }

    pub fn wrapper_path(&self) -> &Path {
        &self.wrapper
    }

    pub fn public_key_path(&self) -> &Path {
        &self.public_key
    }

    pub fn key_locator_path(&self) -> &Path {
        &self.key_locator
    }

    pub fn invocation_log_path(&self) -> &Path {
        &self.invocation_log
    }

    pub fn ready_path(&self) -> &Path {
        &self.ready
    }

    pub fn release_path(&self) -> &Path {
        &self.release
    }

    pub fn replay_signature_path(&self) -> &Path {
        &self.replay_signature
    }

    pub fn public_key(&self) -> PublicKey {
        canonical_public_key(self.identity.seed())
    }

    pub fn fingerprint(&self) -> String {
        self.public_key().fingerprint(HashAlg::Sha256).to_string()
    }

    pub fn mode(&self) -> ApprovalSignerMode {
        self.read_control().mode
    }

    pub fn flags(&self) -> u8 {
        self.read_control().flags
    }

    pub fn counter(&self) -> u32 {
        self.read_control().counter
    }

    pub fn set_mode(&self, mode: ApprovalSignerMode) {
        let mut control = self.read_control();
        control.mode = mode;
        self.clear_markers();
        self.write_control(control);
    }

    pub fn set_flags(&self, flags: u8) {
        let mut control = self.read_control();
        control.flags = flags;
        self.write_control(control);
    }

    pub fn set_counter(&self, counter: u32) {
        let mut control = self.read_control();
        control.counter = counter;
        self.write_control(control);
    }

    pub fn configure(&self, mode: ApprovalSignerMode, flags: u8, counter: u32) {
        self.clear_markers();
        self.write_control(FixtureControl {
            identity: self.identity,
            mode,
            flags,
            counter,
        });
    }

    fn read_control(&self) -> FixtureControl {
        assert_private_regular(&self.key_locator, "approval signer key locator");
        let raw = fs::read_to_string(&self.key_locator).unwrap_or_else(|error| {
            panic!(
                "failed to read signer key locator {}: {error}",
                self.key_locator.display()
            )
        });
        let control = FixtureControl::parse(&raw).unwrap_or_else(|error| panic!("{error}"));
        assert_eq!(
            control.identity, self.identity,
            "signer key locator identity changed"
        );
        control
    }

    fn write_control(&self, control: FixtureControl) {
        atomic_write_private(&self.key_locator, control.encode().as_bytes());
    }

    pub fn signing_args(&self) -> Vec<String> {
        self.signing_args_with_provider_and_timeout(None, DEFAULT_TIMEOUT_SECONDS)
    }

    pub fn signing_args_with_timeout(&self, timeout_seconds: u64) -> Vec<String> {
        self.signing_args_with_provider_and_timeout(None, timeout_seconds)
    }

    pub fn signing_args_with_provider(&self, provider: &Path) -> Vec<String> {
        self.signing_args_with_provider_and_timeout(Some(provider), DEFAULT_TIMEOUT_SECONDS)
    }

    pub fn signing_args_with_provider_and_timeout(
        &self,
        provider: Option<&Path>,
        timeout_seconds: u64,
    ) -> Vec<String> {
        let mut args = vec![
            "--approval-key".to_string(),
            path_text(&self.key_locator),
            "--approval-signer".to_string(),
            path_text(&self.wrapper),
        ];
        if let Some(provider) = provider {
            assert!(
                provider.is_absolute(),
                "test SK provider path must be absolute"
            );
            args.extend(["--approval-sk-provider".to_string(), path_text(provider)]);
        }
        args.extend([
            "--approval-timeout-seconds".to_string(),
            timeout_seconds.to_string(),
        ]);
        args
    }

    pub fn enroll_args(&self) -> Vec<String> {
        let mut args = vec![
            "approval".to_string(),
            "enroll".to_string(),
            "--public-key".to_string(),
            path_text(&self.public_key),
            "--confirm-fingerprint".to_string(),
            self.fingerprint(),
        ];
        args.extend(self.signing_args());
        args
    }

    pub fn rotation_args(&self, next: &TestApprovalSigner) -> Vec<String> {
        self.rotation_args_with_timeout(next, DEFAULT_TIMEOUT_SECONDS)
    }

    pub fn rotation_args_with_timeout(
        &self,
        next: &TestApprovalSigner,
        timeout_seconds: u64,
    ) -> Vec<String> {
        assert_ne!(
            self.identity, next.identity,
            "rotation fixtures must use distinct deterministic identities"
        );
        assert_eq!(
            self.root.parent(),
            next.root.parent(),
            "rotation fixtures must share one project root"
        );
        vec![
            "approval".to_string(),
            "rotate".to_string(),
            "--public-key".to_string(),
            path_text(&next.public_key),
            "--confirm-fingerprint".to_string(),
            next.fingerprint(),
            "--current-key".to_string(),
            path_text(&self.key_locator),
            "--new-key".to_string(),
            path_text(&next.key_locator),
            "--approval-signer".to_string(),
            path_text(&self.wrapper),
            "--approval-timeout-seconds".to_string(),
            timeout_seconds.to_string(),
        ]
    }

    pub fn review_args(&self, batch_id: &str) -> Vec<String> {
        let mut args = vec![
            "conflict".to_string(),
            "batch".to_string(),
            "review".to_string(),
            batch_id.to_string(),
        ];
        args.extend(self.signing_args());
        args
    }

    pub fn apply_args(&self, batch_id: &str, review_digest: &str) -> Vec<String> {
        let mut args = vec![
            "conflict".to_string(),
            "batch".to_string(),
            "apply".to_string(),
            batch_id.to_string(),
            "--approve".to_string(),
            review_digest.to_string(),
        ];
        args.extend(self.signing_args());
        args
    }

    pub fn accept_args(&self, conflict_id: &str) -> Vec<String> {
        let mut args = vec![
            "conflict".to_string(),
            "accept".to_string(),
            conflict_id.to_string(),
        ];
        args.extend(self.signing_args());
        args
    }

    pub fn resolve_args(&self, conflict_id: &str, keep: &str) -> Vec<String> {
        let mut args = vec![
            "conflict".to_string(),
            "resolve".to_string(),
            conflict_id.to_string(),
            "--keep".to_string(),
            keep.to_string(),
        ];
        args.extend(self.signing_args());
        args
    }

    pub fn signature_path(challenge: &Path) -> PathBuf {
        let mut output = challenge.as_os_str().to_os_string();
        output.push(".sig");
        PathBuf::from(output)
    }

    pub fn remember_signature(&self, challenge: &Path) {
        let signature = fs::read(Self::signature_path(challenge)).unwrap_or_else(|error| {
            panic!(
                "failed to read signature for replay from {}: {error}",
                challenge.display()
            )
        });
        atomic_write_private(&self.replay_signature, &signature);
    }

    pub fn set_replay_signature(&self, signature: &[u8]) {
        atomic_write_private(&self.replay_signature, signature);
    }

    pub fn clear_markers(&self) {
        remove_file_if_exists(&self.ready);
        remove_file_if_exists(&self.release);
    }

    pub fn release(&self) {
        write_new_private(&self.release, b"release\n", 0o600);
    }

    pub fn wait_until_ready(&self, timeout: Duration) {
        let started = Instant::now();
        loop {
            match fs::symlink_metadata(&self.ready) {
                Ok(metadata) if metadata.file_type().is_file() => return,
                Ok(_) => panic!(
                    "signer ready marker {} is not a regular file",
                    self.ready.display()
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                Err(error) => panic!(
                    "failed to inspect signer ready marker {}: {error}",
                    self.ready.display()
                ),
            }
            assert!(
                started.elapsed() < timeout,
                "signer did not publish ready marker {} within {timeout:?}",
                self.ready.display()
            );
            thread::sleep(POLL_INTERVAL);
        }
    }

    pub fn invocation_log(&self) -> Vec<u8> {
        fs::read(&self.invocation_log).unwrap_or_else(|error| {
            panic!(
                "failed to read signer invocation log {}: {error}",
                self.invocation_log.display()
            )
        })
    }

    pub fn invocation_count(&self) -> usize {
        self.invocations().len()
    }

    pub fn invocations(&self) -> Vec<Vec<OsString>> {
        let log = self.invocation_log();
        let fields = log.split(|byte| *byte == 0).collect::<Vec<_>>();
        let mut cursor = 0;
        let mut invocations = Vec::new();
        while cursor < fields.len() && !fields[cursor].is_empty() {
            assert_eq!(fields[cursor], b"BEGIN", "malformed signer invocation log");
            cursor += 1;
            let mut arguments = Vec::new();
            loop {
                assert!(cursor < fields.len(), "truncated signer invocation log");
                match fields[cursor] {
                    b"END" => {
                        cursor += 1;
                        invocations.push(arguments);
                        break;
                    }
                    b"ARG" => {
                        cursor += 1;
                        assert!(
                            cursor < fields.len(),
                            "truncated signer invocation argument"
                        );
                        arguments.push(OsString::from_vec(fields[cursor].to_vec()));
                        cursor += 1;
                    }
                    field => panic!("malformed signer invocation field {field:?}"),
                }
            }
        }
        assert!(
            fields[cursor..].iter().all(|field| field.is_empty()),
            "signer invocation log has trailing data"
        );
        invocations
    }

    pub fn clear_invocations(&self) {
        assert_private_regular(&self.invocation_log, "approval signer invocation log");
        let file = OpenOptions::new()
            .write(true)
            .truncate(true)
            .open(&self.invocation_log)
            .unwrap_or_else(|error| {
                panic!(
                    "failed to clear signer invocation log {}: {error}",
                    self.invocation_log.display()
                )
            });
        file.sync_all().unwrap();
    }
}

/// Run the embedded deterministic signer when invoked by the fixture wrapper.
///
/// Returns `false` during an ordinary integration-test run, allowing the
/// crate-root helper test to pass harmlessly. If the process marker exists but
/// is invalid, this panics rather than silently skipping the signer.
pub fn run_signer_process_if_requested() -> bool {
    match env::var_os(PROCESS_ENV) {
        None => return false,
        Some(value) if value == OsStr::new("1") => {}
        Some(value) => panic!("invalid {PROCESS_ENV} marker {value:?}"),
    }

    let challenge = required_env_path(CHALLENGE_ENV);
    let metadata = fs::symlink_metadata(&challenge).unwrap_or_else(|error| {
        panic!(
            "failed to inspect exact signer challenge {}: {error}",
            challenge.display()
        )
    });
    assert!(
        metadata.file_type().is_file(),
        "signer challenge {} must be a regular file",
        challenge.display()
    );
    let message = fs::read(&challenge).unwrap_or_else(|error| {
        panic!(
            "failed to read exact signer challenge {}: {error}",
            challenge.display()
        )
    });
    let namespace = required_env_utf8(NAMESPACE_ENV);
    assert!(!namespace.is_empty(), "signer namespace must not be empty");
    let hash_alg = match required_env_utf8(HASH_ALG_ENV).as_str() {
        "sha256" => HashAlg::Sha256,
        "sha512" => HashAlg::Sha512,
        other => panic!("unsupported test signer hash algorithm {other:?}"),
    };
    let key_locator = required_env_path(KEY_LOCATOR_ENV);
    assert_private_regular(&key_locator, "approval signer key locator");
    let control_raw = fs::read_to_string(&key_locator).unwrap_or_else(|error| {
        panic!(
            "failed to read approval signer key locator {}: {error}",
            key_locator.display()
        )
    });
    let control = FixtureControl::parse(&control_raw).unwrap_or_else(|error| panic!("{error}"));

    // Ensure the wrapper exported the optional provider field even though the
    // deterministic signer does not impersonate or load a provider.
    let _provider = env::var_os(PROVIDER_ENV)
        .unwrap_or_else(|| panic!("missing wrapper-established {PROVIDER_ENV}"));

    if control.mode == ApprovalSignerMode::HangUntilReleased {
        let ready = required_env_path(READY_ENV);
        let release = required_env_path(RELEASE_ENV);
        publish_new_private(&ready, b"ready\n", 0o600);
        loop {
            match fs::symlink_metadata(&release) {
                Ok(metadata) if metadata.file_type().is_file() => break,
                Ok(_) => panic!(
                    "signer release marker {} is not a regular file",
                    release.display()
                ),
                Err(error) if error.kind() == io::ErrorKind::NotFound => {
                    thread::sleep(POLL_INTERVAL)
                }
                Err(error) => panic!(
                    "failed to inspect signer release marker {}: {error}",
                    release.display()
                ),
            }
        }
    }

    let output_path = TestApprovalSigner::signature_path(&challenge);
    match control.mode {
        ApprovalSignerMode::Malformed => {
            write_new_private(&output_path, b"not an OpenSSH SSHSIG\n", 0o600);
            return true;
        }
        ApprovalSignerMode::Replay => {
            let replay = required_env_path(REPLAY_ENV);
            assert_private_regular(&replay, "stored replay signature");
            let bytes = fs::read(&replay).unwrap_or_else(|error| {
                panic!(
                    "failed to read stored replay signature {}: {error}",
                    replay.display()
                )
            });
            write_new_private(&output_path, &bytes, 0o600);
            return true;
        }
        _ => {}
    }

    let flags = match control.mode {
        ApprovalSignerMode::MissingUserPresence => control.flags & !USER_PRESENCE_FLAG,
        ApprovalSignerMode::MissingUserVerification => control.flags & !USER_VERIFICATION_FLAG,
        _ => control.flags,
    };
    let signing_identity = if control.mode == ApprovalSignerMode::WrongKey {
        control.identity.other()
    } else {
        control.identity
    };
    let seed = signing_identity.seed();
    let signed_message = if control.mode == ApprovalSignerMode::WrongMessage {
        let mut wrong = message.clone();
        wrong.extend_from_slice(b"\nrem-test-intentionally-wrong-message");
        wrong
    } else {
        message
    };
    let encoded = make_sk_sshsig(
        seed,
        &namespace,
        hash_alg,
        &signed_message,
        flags,
        control.counter,
    );
    write_new_private(&output_path, &encoded, 0o600);
    atomic_write_private(&required_env_path(REPLAY_ENV), &encoded);

    if control.mode == ApprovalSignerMode::NonzeroAfterOutput {
        std::process::exit(SIGNER_FAILURE_EXIT);
    }
    true
}

fn make_sk_sshsig(
    seed: &[u8; 32],
    namespace: &str,
    hash_alg: HashAlg,
    message: &[u8],
    flags: u8,
    counter: u32,
) -> Vec<u8> {
    let sshsig_signed_data = SshSig::signed_data(namespace, hash_alg, message)
        .expect("test SSHSIG signed data should encode");
    let mut authenticator_data = Vec::with_capacity(69);
    authenticator_data.extend_from_slice(&Sha256::digest(SK_APPLICATION.as_bytes()));
    authenticator_data.push(flags);
    authenticator_data.extend_from_slice(&counter.to_be_bytes());
    authenticator_data.extend_from_slice(&Sha256::digest(&sshsig_signed_data));

    let signing_key = SigningKey::from_bytes(seed);
    let mut signature_bytes = signing_key.sign(&authenticator_data).to_bytes().to_vec();
    signature_bytes.push(flags);
    signature_bytes.extend_from_slice(&counter.to_be_bytes());
    let signature = Signature::new(Algorithm::SkEd25519, signature_bytes)
        .expect("test SK signature should have the OpenSSH wire length");
    let public_key = canonical_public_key(seed);
    let sshsig = SshSig::new(
        public_key.key_data().clone(),
        namespace,
        hash_alg,
        signature,
    )
    .expect("test SSHSIG should encode");
    sshsig
        .to_pem(LineEnding::LF)
        .expect("test SSHSIG PEM should encode")
        .into_bytes()
}

fn canonical_public_key(seed: &[u8; 32]) -> PublicKey {
    let signing_key = SigningKey::from_bytes(seed);
    let ed25519 = Ed25519PublicKey::from(signing_key.verifying_key());
    let sk = SkEd25519::new(ed25519, SK_APPLICATION);
    PublicKey::new(KeyData::from(sk), "")
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SnapshotEntryKind {
    File,
    Directory,
    Symlink,
    Other,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct SnapshotEntry {
    pub kind: SnapshotEntryKind,
    pub mode: u32,
    pub bytes: Vec<u8>,
}

/// Byte-exact state used to prove that a rejected approval was atomic.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ApprovalSnapshot {
    pub symbolic_head: Vec<u8>,
    pub head: Vec<u8>,
    pub commit: Vec<u8>,
    pub status: Vec<u8>,
    pub raw_index: Option<Vec<u8>>,
    pub tree: Vec<u8>,
    pub tracked_vault_files: BTreeMap<PathBuf, SnapshotEntry>,
    pub local_vault_files: BTreeMap<PathBuf, SnapshotEntry>,
    pub config_files: BTreeMap<PathBuf, SnapshotEntry>,
    pub signer_invocation_log: Vec<u8>,
}

impl ApprovalSnapshot {
    pub fn capture(vault: &Path, rem_home: &Path, signer: &TestApprovalSigner) -> Self {
        let symbolic_head = git_stdout(vault, &["rev-parse", "--symbolic-full-name", "HEAD"]);
        let head = git_stdout(vault, &["rev-parse", "--verify", "HEAD"]);
        let commit = git_stdout(vault, &["cat-file", "commit", "HEAD"]);
        let status = git_stdout(
            vault,
            &["status", "--porcelain=v1", "-z", "--untracked-files=all"],
        );
        let index_path = git_path(vault, "index");
        let raw_index = match fs::read(&index_path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == io::ErrorKind::NotFound => None,
            Err(error) => panic!(
                "failed to read raw Git index {}: {error}",
                index_path.display()
            ),
        };
        let tree = git_stdout(vault, &["write-tree"]);

        let mut tracked_vault_files = BTreeMap::new();
        for relative in ["approvals", "conflicts", "memories", "archive"] {
            snapshot_node(vault, &vault.join(relative), &mut tracked_vault_files);
        }
        let mut local_vault_files = BTreeMap::new();
        snapshot_node_excluding(
            vault,
            &vault.join(".rem"),
            &mut local_vault_files,
            Some(signer.root()),
        );
        let mut config_files = BTreeMap::new();
        snapshot_node_excluding(rem_home, rem_home, &mut config_files, Some(signer.root()));

        Self {
            symbolic_head,
            head,
            commit,
            status,
            raw_index,
            tree,
            tracked_vault_files,
            local_vault_files,
            config_files,
            signer_invocation_log: signer.invocation_log(),
        }
    }

    pub fn assert_rejected_atomically(
        &self,
        vault: &Path,
        rem_home: &Path,
        signer: &TestApprovalSigner,
        action: &str,
    ) -> Self {
        let after = Self::capture(vault, rem_home, signer);
        self.assert_persistent_unchanged(&after, action);
        after
    }

    pub fn assert_completely_unchanged(
        &self,
        vault: &Path,
        rem_home: &Path,
        signer: &TestApprovalSigner,
        action: &str,
    ) -> Self {
        let after = self.assert_rejected_atomically(vault, rem_home, signer, action);
        assert_eq!(
            after.signer_invocation_log, self.signer_invocation_log,
            "{action} unexpectedly invoked the approval signer"
        );
        after
    }

    pub fn assert_persistent_unchanged(&self, after: &Self, action: &str) {
        assert_eq!(
            after.symbolic_head, self.symbolic_head,
            "{action} changed symbolic HEAD"
        );
        assert_eq!(after.head, self.head, "{action} moved HEAD");
        assert_eq!(
            after.commit, self.commit,
            "{action} changed the HEAD commit object"
        );
        assert_eq!(after.status, self.status, "{action} changed Git status");
        assert_eq!(
            after.raw_index, self.raw_index,
            "{action} changed raw Git index bytes"
        );
        assert_eq!(
            after.tree, self.tree,
            "{action} changed the staged Git tree"
        );
        assert_eq!(
            after.tracked_vault_files, self.tracked_vault_files,
            "{action} changed approval/conflict/memory/archive files"
        );
        assert_eq!(
            after.local_vault_files, self.local_vault_files,
            "{action} changed SQLite/transaction/local vault bytes"
        );
        assert_eq!(
            after.config_files, self.config_files,
            "{action} changed configuration bytes"
        );
    }
}

fn snapshot_node(root: &Path, path: &Path, snapshot: &mut BTreeMap<PathBuf, SnapshotEntry>) {
    snapshot_node_excluding(root, path, snapshot, None);
}

fn snapshot_node_excluding(
    root: &Path,
    path: &Path,
    snapshot: &mut BTreeMap<PathBuf, SnapshotEntry>,
    excluded: Option<&Path>,
) {
    if excluded == Some(path) {
        return;
    }
    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return,
        Err(error) => panic!("failed to snapshot {}: {error}", path.display()),
    };
    let relative = path
        .strip_prefix(root)
        .unwrap_or_else(|_| {
            panic!(
                "snapshot path {} escaped {}",
                path.display(),
                root.display()
            )
        })
        .to_path_buf();
    let file_type = metadata.file_type();
    let (kind, bytes) = if file_type.is_file() {
        (
            SnapshotEntryKind::File,
            fs::read(path).unwrap_or_else(|error| {
                panic!("failed to read snapshot file {}: {error}", path.display())
            }),
        )
    } else if file_type.is_dir() {
        (SnapshotEntryKind::Directory, Vec::new())
    } else if file_type.is_symlink() {
        let target = fs::read_link(path).unwrap_or_else(|error| {
            panic!(
                "failed to read snapshot symlink {}: {error}",
                path.display()
            )
        });
        (
            SnapshotEntryKind::Symlink,
            target.as_os_str().as_bytes().to_vec(),
        )
    } else {
        (SnapshotEntryKind::Other, Vec::new())
    };
    assert!(
        snapshot
            .insert(
                relative,
                SnapshotEntry {
                    kind,
                    mode: metadata.mode(),
                    bytes,
                },
            )
            .is_none(),
        "duplicate snapshot path {}",
        path.display()
    );

    if file_type.is_dir() {
        let mut children = fs::read_dir(path)
            .unwrap_or_else(|error| {
                panic!("failed to list snapshot path {}: {error}", path.display())
            })
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>();
        children.sort();
        for child in children {
            snapshot_node_excluding(root, &child, snapshot, excluded);
        }
    }
}

fn git_stdout(root: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .env("GIT_OPTIONAL_LOCKS", "0")
        .arg("-C")
        .arg(root)
        .args(args)
        .output()
        .unwrap_or_else(|error| panic!("failed to execute git {args:?}: {error}"));
    assert!(
        output.status.success(),
        "git {args:?} failed with {}\nstdout:\n{}\nstderr:\n{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn git_path(root: &Path, name: &str) -> PathBuf {
    let mut raw = git_stdout(root, &["rev-parse", "--git-path", name]);
    while matches!(raw.last(), Some(b'\n' | b'\r')) {
        raw.pop();
    }
    let path = PathBuf::from(OsString::from_vec(raw));
    if path.is_absolute() {
        path
    } else {
        root.join(path)
    }
}

fn required_env_path(name: &str) -> PathBuf {
    PathBuf::from(env::var_os(name).unwrap_or_else(|| panic!("missing wrapper-established {name}")))
}

fn required_env_utf8(name: &str) -> String {
    env::var(name).unwrap_or_else(|error| panic!("invalid wrapper-established {name}: {error}"))
}

fn ensure_exact_file(path: &Path, expected: &[u8], mode: u32) {
    match fs::symlink_metadata(path) {
        Ok(_) => {
            assert_private_regular(path, "approval signer fixture file");
            assert_eq!(
                fs::symlink_metadata(path).unwrap().mode() & 0o777,
                mode,
                "fixture file {} has unsafe permissions",
                path.display()
            );
            let actual = fs::read(path).unwrap_or_else(|error| {
                panic!("failed to read fixture file {}: {error}", path.display())
            });
            assert_eq!(
                actual,
                expected,
                "fixture file {} has unexpected bytes",
                path.display()
            );
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            write_new_private(path, expected, mode)
        }
        Err(error) => panic!("failed to inspect fixture file {}: {error}", path.display()),
    }
}

fn write_new_private(path: &Path, bytes: &[u8], mode: u32) {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(mode)
        .open(path)
        .unwrap_or_else(|error| {
            panic!("failed to create private file {}: {error}", path.display())
        });
    file.write_all(bytes)
        .unwrap_or_else(|error| panic!("failed to write private file {}: {error}", path.display()));
    set_mode_exact(path, mode);
    file.sync_all()
        .unwrap_or_else(|error| panic!("failed to sync private file {}: {error}", path.display()));
}

/// Publish a marker only after its bytes, permissions, and file contents are
/// fully durable. A waiter may unlink `path` immediately after observing it,
/// so no path-based operation is permitted after the rename.
fn publish_new_private(path: &Path, bytes: &[u8], mode: u32) {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => panic!("private marker {} already exists", path.display()),
        Err(error) => panic!(
            "failed to inspect private marker {}: {error}",
            path.display()
        ),
    }
    let mut temporary_name = path.as_os_str().to_os_string();
    temporary_name.push(format!(".publish-{}", std::process::id()));
    let temporary = PathBuf::from(temporary_name);
    remove_file_if_exists(&temporary);
    write_new_private(&temporary, bytes, mode);
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Ok(_) => {
            let _ = fs::remove_file(&temporary);
            panic!(
                "private marker {} appeared before publication",
                path.display()
            );
        }
        Err(error) => {
            let _ = fs::remove_file(&temporary);
            panic!(
                "failed to recheck private marker {}: {error}",
                path.display()
            );
        }
    }
    fs::rename(&temporary, path).unwrap_or_else(|error| {
        let _ = fs::remove_file(&temporary);
        panic!(
            "failed to publish private marker {}: {error}",
            path.display()
        )
    });
}

fn atomic_write_private(path: &Path, bytes: &[u8]) {
    match fs::symlink_metadata(path) {
        Ok(_) => assert_private_regular(path, "private fixture control file"),
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => panic!(
            "failed to inspect private fixture file {}: {error}",
            path.display()
        ),
    }
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    remove_file_if_exists(&temporary);
    write_new_private(&temporary, bytes, 0o600);
    fs::rename(&temporary, path).unwrap_or_else(|error| {
        let _ = fs::remove_file(&temporary);
        panic!("failed to atomically replace {}: {error}", path.display())
    });
}

fn remove_file_if_exists(path: &Path) {
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => panic!(
            "failed to remove fixture marker {}: {error}",
            path.display()
        ),
    }
}

fn assert_private_directory(path: &Path, label: &str) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("failed to inspect {label} {}: {error}", path.display()));
    assert!(
        metadata.file_type().is_dir(),
        "{label} {} must be a directory",
        path.display()
    );
    assert_eq!(
        metadata.mode() & 0o777,
        0o700,
        "{label} {} must have mode 0700",
        path.display()
    );
}

fn assert_private_regular(path: &Path, label: &str) {
    let metadata = fs::symlink_metadata(path)
        .unwrap_or_else(|error| panic!("failed to inspect {label} {}: {error}", path.display()));
    assert!(
        metadata.file_type().is_file(),
        "{label} {} must be a regular file",
        path.display()
    );
    assert_eq!(
        metadata.mode() & 0o077,
        0,
        "{label} {} is accessible outside its owner",
        path.display()
    );
}

fn set_mode_exact(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode))
        .unwrap_or_else(|error| panic!("failed to set permissions on {}: {error}", path.display()));
}

fn shell_quote(value: impl AsRef<OsStr>) -> String {
    let value = value.as_ref();
    let value = value
        .to_str()
        .unwrap_or_else(|| panic!("fixture shell path is not UTF-8: {value:?}"));
    format!("'{}'", value.replace('\'', "'\"'\"'"))
}

fn path_text(path: &Path) -> String {
    path.to_str()
        .unwrap_or_else(|| panic!("test CLI path is not UTF-8: {}", path.display()))
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deterministic_sk_sshsig_is_valid_and_carries_the_fido_trailer() {
        let namespace = "rem-conflict-review-v1";
        let message = b"canonical approval challenge\0with exact bytes";
        let encoded = make_sk_sshsig(
            &PRIMARY_SEED,
            namespace,
            HashAlg::Sha512,
            message,
            REQUIRED_SK_FLAGS,
            0x0102_0304,
        );
        let signature = SshSig::from_pem(&encoded).unwrap();
        let public_key = canonical_public_key(&PRIMARY_SEED);

        public_key.verify(namespace, message, &signature).unwrap();
        assert_eq!(signature.algorithm(), Algorithm::SkEd25519);
        assert_eq!(signature.hash_alg(), HashAlg::Sha512);
        assert_eq!(signature.namespace(), namespace);
        assert_eq!(
            &signature.signature_bytes()[64..],
            &[REQUIRED_SK_FLAGS, 1, 2, 3, 4]
        );
        assert_eq!(
            public_key.key_data().sk_ed25519().unwrap().application(),
            SK_APPLICATION
        );
    }

    #[test]
    fn fixture_reopen_preserves_control_and_has_no_private_key_material() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = TestApprovalSigner::ensure_in(temporary.path());
        fixture.configure(ApprovalSignerMode::WrongMessage, 0x85, 91);

        let reopened = TestApprovalSigner::ensure_in(temporary.path());
        assert_eq!(reopened.root(), fixture.root());
        assert_eq!(reopened.mode(), ApprovalSignerMode::WrongMessage);
        assert_eq!(reopened.flags(), 0x85);
        assert_eq!(reopened.counter(), 91);
        assert_eq!(reopened.invocation_count(), 0);

        let locator = fs::read_to_string(reopened.key_locator_path()).unwrap();
        assert!(locator.starts_with(&format!("fixture={FIXTURE_VERSION}\n")));
        assert!(!locator.contains("PRIVATE KEY"));
        assert_eq!(
            fs::symlink_metadata(reopened.wrapper_path())
                .unwrap()
                .mode()
                & 0o777,
            0o700
        );
        assert_eq!(
            fs::symlink_metadata(reopened.public_key_path())
                .unwrap()
                .mode()
                & 0o777,
            0o600
        );
        let syntax = Command::new("/bin/sh")
            .arg("-n")
            .arg(reopened.wrapper_path())
            .output()
            .unwrap();
        assert!(
            syntax.status.success(),
            "wrapper shell syntax failed: {}",
            String::from_utf8_lossy(&syntax.stderr)
        );
    }

    #[test]
    fn secondary_identity_is_distinct_and_rotation_args_bind_both_keys() {
        let temporary = tempfile::tempdir().unwrap();
        let primary = TestApprovalSigner::ensure_in(temporary.path());
        let secondary = TestApprovalSigner::ensure_secondary_in(temporary.path());

        assert_eq!(primary.identity(), ApprovalSignerIdentity::Primary);
        assert_eq!(secondary.identity(), ApprovalSignerIdentity::Secondary);
        assert_ne!(primary.public_key(), secondary.public_key());
        assert_ne!(primary.fingerprint(), secondary.fingerprint());
        assert_ne!(primary.key_locator_path(), secondary.key_locator_path());

        let args = primary.rotation_args_with_timeout(&secondary, 11);
        assert_eq!(args[0..2], ["approval", "rotate"]);
        assert!(
            args.iter()
                .any(|arg| arg == &path_text(primary.key_locator_path()))
        );
        assert!(
            args.iter()
                .any(|arg| arg == &path_text(secondary.key_locator_path()))
        );
        assert!(args.iter().any(|arg| arg == &secondary.fingerprint()));
        assert_eq!(args.last().map(String::as_str), Some("11"));
    }

    #[test]
    fn wrapper_parser_keeps_challenge_after_provider_argument() {
        let temporary = tempfile::tempdir().unwrap();
        let fixture = TestApprovalSigner::ensure_in(temporary.path());
        let provider = temporary.path().join("provider-for-argv-check.so");
        let challenge = temporary.path().join("challenge");
        write_new_private(&provider, b"argv-only provider path\n", 0o600);
        write_new_private(&challenge, b"exact challenge bytes\n", 0o600);

        let arguments = vec![
            OsString::from("-Y"),
            OsString::from("sign"),
            OsString::from("-f"),
            fixture.key_locator_path().as_os_str().to_os_string(),
            OsString::from("-n"),
            OsString::from("rem-conflict-apply-v1"),
            OsString::from("-O"),
            OsString::from("hashalg=sha512"),
            OsString::from("-w"),
            provider.as_os_str().to_os_string(),
            challenge.as_os_str().to_os_string(),
        ];
        let output = Command::new(fixture.wrapper_path())
            .args(&arguments)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "provider argv wrapper failed with {}\nstdout:\n{}\nstderr:\n{}",
            output.status,
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(fixture.invocations(), vec![arguments]);
    }
}
