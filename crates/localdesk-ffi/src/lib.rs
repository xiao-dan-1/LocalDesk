//! Mobile session and compressed-video bindings. Decoding belongs to the native shell.
mod delivery;
mod session;
mod store;
mod types;
pub use delivery::FfiSessionConsumer;
pub use session::FfiSessionClient;
pub use store::FfiKnownHostStore;
pub use types::*;

uniffi::setup_scaffolding!();

#[cfg(test)]
#[path = "../../pbt.rs"]
pub mod pbt;

#[cfg(test)]
#[test]
fn pbt_ffi_input_boundaries() {
    pbt::check(|case| {
        let code = format!("Key{}", case.at(0));
        assert_eq!(web_code_to_hid_scancode(code), None);
        let uri = format!("localdesk://pair?v=1&v=1&name={}", case.text());
        assert!(parse_pairing_uri(uri).is_err());
        let index = (case.at(1) % 26) as u8;
        let key = format!("Key{}", char::from(b'A' + index));
        assert_eq!(web_code_to_hid_scancode(key), Some(4 + u32::from(index)));
    });
}

// Tokio's multi-thread scheduler needs pow(). Resolve it from the NDK archive
// when linking the Android shared object, without bundling it into Rust rlibs.
#[cfg(target_os = "android")]
#[link(name = "m", kind = "static", modifiers = "-bundle")]
extern "C" {}

#[test]
fn pairing_uri_and_hid() {
    let link = format!("localdesk://pair?v=1&addr=127.0.0.1%3A9443&fp={}", "Ab".repeat(32));
    let info = parse_pairing_uri(link.clone()).unwrap();
    assert_eq!(info.address, "127.0.0.1:9443");
    assert_eq!(info.fingerprint, "ab".repeat(32));
    assert!(parse_pairing_uri(link + "&v=1").is_err());
    assert_eq!(web_code_to_hid_scancode("Enter".into()), Some(40));
    assert_eq!(web_code_to_hid_scancode("".into()), None);
}

#[test]
fn permanent_connection_error_categories() {
    use localdesk_transport::{ConnectFailure, PairingRejectedError};
    use localdesk_session::{classify_connect_error, SessionConfigError};
    let classify = |err: anyhow::Error| FfiDisconnectKind::from(classify_connect_error(&err.context("dial")));
    for kind in [ConnectFailure::Protocol, ConnectFailure::Certificate, ConnectFailure::Fingerprint] {
        assert_eq!(classify(kind.into()), FfiDisconnectKind::ProtocolError);
    }
    assert_eq!(classify(SessionConfigError::KnownHostStore.into()), FfiDisconnectKind::KnownHostStore);
    assert_eq!(classify(PairingRejectedError {reason: String::new()}.into()), FfiDisconnectKind::AuthRejected);
    assert_eq!(classify(ConnectFailure::Timeout.into()), FfiDisconnectKind::Recoverable);
}
