use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const UNDEFINED_LABEL: &str = "UNDEFINED";

const APP_NAMESPACE: &[u8] = b"rem/device-label/v1";
const LABEL_DIGEST_BYTES: usize = 16;
const MAX_OS_LABEL_LEN: usize = 24;
const NATIVE_ID_HEX_LENGTHS: [usize; 2] = [32, 64];
#[cfg(debug_assertions)]
const TEST_MACHINE_ID_ENV: &str = "REM_TEST_MACHINE_ID";

type HmacSha256 = Hmac<Sha256>;

/// Returns a stable REM pseudonym for this OS installation without exposing the
/// native identifier. Acquisition and validation failures deliberately degrade
/// to `UNDEFINED` so device metadata can never block a vault transaction.
pub fn current_label() -> String {
    native_machine_id()
        .and_then(|raw_id| derive_label(std::env::consts::OS, &raw_id))
        .unwrap_or_else(|| UNDEFINED_LABEL.to_string())
}

pub fn derive_label(os: &str, raw_id: &str) -> Option<String> {
    let os = normalize_os(os)?;
    let raw_id = normalize_native_id(raw_id)?;
    let mut mac = HmacSha256::new_from_slice(raw_id.as_bytes())
        .expect("HMAC-SHA256 accepts native identifiers of any length");
    mac.update(APP_NAMESPACE);
    let digest = mac.finalize().into_bytes();
    let fingerprint = digest[..LABEL_DIGEST_BYTES]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect::<String>();
    Some(format!("{os}-{fingerprint}"))
}

pub fn is_valid_label(label: &str) -> bool {
    if label == UNDEFINED_LABEL {
        return true;
    }
    let Some((os, fingerprint)) = label.split_once('-') else {
        return false;
    };
    !os.is_empty()
        && os.len() <= MAX_OS_LABEL_LEN
        && os
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
        && fingerprint.len() == LABEL_DIGEST_BYTES * 2
        && fingerprint
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn normalize_os(os: &str) -> Option<String> {
    let os = os.trim().to_ascii_lowercase();
    (!os.is_empty()
        && os.len() <= MAX_OS_LABEL_LEN
        && os
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit()))
    .then_some(os)
}

fn normalize_native_id(raw_id: &str) -> Option<String> {
    let raw_id = raw_id.trim();
    let raw_id = if let Some(inner) = raw_id
        .strip_prefix('{')
        .and_then(|value| value.strip_suffix('}'))
    {
        inner
    } else if raw_id.contains('{') || raw_id.contains('}') {
        return None;
    } else {
        raw_id
    };
    let mut normalized = String::new();
    for character in raw_id.chars() {
        if character.is_ascii_hexdigit() {
            normalized.push(character.to_ascii_lowercase());
        } else if character == '-' {
            continue;
        } else {
            return None;
        }
    }
    if !NATIVE_ID_HEX_LENGTHS.contains(&normalized.len())
        || normalized.bytes().all(|byte| byte == b'0')
        || normalized.bytes().all(|byte| byte == b'f')
    {
        return None;
    }
    Some(normalized)
}

fn native_machine_id() -> Option<String> {
    // Integration tests need deterministic identities. Release builds compile
    // this override out, so production callers always use the native provider.
    #[cfg(debug_assertions)]
    if let Some(value) = std::env::var_os(TEST_MACHINE_ID_ENV) {
        return value.into_string().ok();
    }

    native_machine_id_from_os()
}

#[cfg(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "illumos"
))]
fn native_machine_id_from_os() -> Option<String> {
    machine_uid::get().ok()
}

#[cfg(not(any(
    target_os = "linux",
    target_os = "macos",
    target_os = "windows",
    target_os = "freebsd",
    target_os = "dragonfly",
    target_os = "openbsd",
    target_os = "netbsd",
    target_os = "illumos"
)))]
fn native_machine_id_from_os() -> Option<String> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn device_label_is_stable_and_os_scoped() {
        let raw = "00112233-4455-6677-8899-AABBCCDDEEFF";
        let macos = derive_label("macos", raw).unwrap();
        assert_eq!(macos, derive_label("MACOS", raw).unwrap());
        assert!(macos.starts_with("macos-"));
        assert_eq!(macos.len(), "macos-".len() + 32);
        assert_ne!(macos, derive_label("linux", raw).unwrap());
        assert_ne!(
            macos,
            derive_label("macos", "10112233-4455-6677-8899-AABBCCDDEEFF").unwrap()
        );
        assert!(is_valid_label(&macos));
    }

    #[test]
    fn raw_identifier_format_is_canonicalized_before_derivation() {
        let compact = derive_label("windows", "00112233445566778899aabbccddeeff");
        let decorated = derive_label("windows", " {00112233-4455-6677-8899-AABBCCDDEEFF}\n");
        assert_eq!(compact, decorated);
    }

    #[test]
    fn label_derivation_is_pinned_to_a_versioned_known_vector() {
        assert_eq!(
            derive_label("macos", "00112233445566778899aabbccddeeff").as_deref(),
            Some("macos-78bfde5d5b11833e5fa98c29aefb0ef2")
        );
    }

    #[test]
    fn weak_and_structurally_hostile_identifiers_are_rejected() {
        for raw in [
            "deadbeef",
            "00112233445566778899aabbccddeef",
            "00112233445566778899aabbccddeeff0",
            "0011223344556677 8899aabbccddeeff",
            "{00112233445566778899aabbccddeeff",
            "00112233445566778899aabbccddeeff}",
            "{{00112233445566778899aabbccddeeff}}",
        ] {
            assert_eq!(derive_label("linux", raw), None, "raw={raw:?}");
        }
        assert!(derive_label("linux", "00112233445566778899aabbccddeeff").is_some());
        assert!(
            derive_label(
                "linux",
                "00112233445566778899aabbccddeeff00112233445566778899aabbccddeeff",
            )
            .is_some()
        );
    }

    #[test]
    fn identifier_length_and_ascii_control_matrix_fails_closed() {
        for length in 0..=80 {
            let raw = "a".repeat(length);
            assert_eq!(
                derive_label("linux", &raw).is_some(),
                matches!(length, 32 | 64),
                "length={length}"
            );
        }
        for sentinel in ['0', 'f', 'F'] {
            for length in NATIVE_ID_HEX_LENGTHS {
                assert_eq!(
                    derive_label("linux", &sentinel.to_string().repeat(length)),
                    None,
                    "sentinel={sentinel:?} length={length}"
                );
            }
        }

        let prefix = "0011223344556677";
        let suffix = "8899aabbccddeeff";
        for byte in (0..=31).chain([127]) {
            let raw = format!("{prefix}{}{suffix}", char::from(byte));
            assert_eq!(derive_label("linux", &raw), None, "control=0x{byte:02x}");
        }
        assert_eq!(
            derive_label("linux", "00112233445566778899aabbccddeefé"),
            None
        );
    }

    #[test]
    fn unusable_identifiers_and_labels_are_rejected() {
        for raw in ["", "  ", "1", "0000-0000", "FFFF-FFFF", "not-a-uuid"] {
            assert_eq!(derive_label("linux", raw), None, "raw={raw:?}");
        }
        for label in [
            "",
            "undefined",
            "macos-short",
            "macOS-00112233445566778899aabbccddeeff",
            "macos-00112233445566778899AABBCCDDEEFF",
            "macos-00112233445566778899aabbccddeefg",
        ] {
            assert!(!is_valid_label(label), "label={label:?}");
        }
        assert!(is_valid_label(UNDEFINED_LABEL));
    }

    #[test]
    fn label_validation_rejects_boundary_and_control_character_ambiguity() {
        let fingerprint = "00112233445566778899aabbccddeeff";
        assert!(is_valid_label(&format!("{}-{fingerprint}", "a".repeat(24))));
        for label in [
            format!("{}-{fingerprint}", "a".repeat(25)),
            format!("linux--{fingerprint}"),
            format!("linux-{fingerprint}\n"),
            format!("linux-{fingerprint}\0"),
            format!("linux-{fingerprint}-extra"),
            format!("linux_1-{fingerprint}"),
            "UNDEFINED ".to_string(),
        ] {
            assert!(!is_valid_label(&label), "label={label:?}");
        }
    }
}
