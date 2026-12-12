//! Compile-time validation for gateway environment configuration.

/// Validates a Wi-Fi SSID at compile time (1..=32 bytes).
pub const fn validate_ssid(ssid: &'static str) -> &'static str {
    let len = ssid.len();
    assert!(len >= 1 && len <= 32, "WIFI_SSID must be 1..=32 bytes");
    ssid
}

/// Validates a WPA2 passphrase at compile time (1..=64 bytes).
pub const fn validate_password(password: &'static str) -> &'static str {
    let len = password.len();
    assert!(len >= 1 && len <= 64, "WIFI_PASSWORD must be 1..=64 bytes");
    password
}

/// Validates a gateway bearer token at compile time (non-empty printable ASCII, no whitespace).
pub const fn validate_token(token: &'static str) -> &'static str {
    let bytes = token.as_bytes();
    assert!(!bytes.is_empty(), "GATEWAY_TOKEN must not be empty");
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        assert!(b >= 0x21 && b <= 0x7E, "GATEWAY_TOKEN must be printable ASCII without whitespace");
        i += 1;
    }
    token
}

/// Parses `host:port` (IPv4 literal or DNS hostname) at compile time.
pub const fn parse_server_addr(addr: &'static str) -> (&'static str, u16) {
    let bytes = addr.as_bytes();
    assert!(!bytes.is_empty(), "SERVER_ADDR must be host:port");

    let mut colon = None;
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        assert!(b >= 0x21 && b <= 0x7E, "SERVER_ADDR must not contain whitespace or control chars");
        if b == b':' {
            assert!(colon.is_none(), "SERVER_ADDR must contain exactly one ':' (host:port)");
            colon = Some(i);
        }
        i += 1;
    }

    let Some(colon_idx) = colon else {
        panic!("SERVER_ADDR must be host:port, e.g. 192.168.1.10:8080");
    };
    assert!(colon_idx > 0, "SERVER_ADDR host must not be empty");
    assert!(colon_idx + 1 < bytes.len(), "SERVER_ADDR port must not be empty");

    let (host, port_with_colon) = addr.split_at(colon_idx);
    let port_bytes = port_with_colon.as_bytes();
    let mut port: u32 = 0;
    let mut j = 1;
    while j < port_bytes.len() {
        let b = port_bytes[j];
        assert!(b >= b'0' && b <= b'9', "SERVER_ADDR port must be numeric");
        port = port * 10 + (b - b'0') as u32;
        assert!(port <= 65535, "SERVER_ADDR port must be <= 65535");
        j += 1;
    }
    assert!(port >= 1, "SERVER_ADDR port must be >= 1");

    (host, port as u16)
}

pub fn self_check() {
    assert_eq!(validate_ssid("hackstage"), "hackstage");
    assert_eq!(validate_password("secret123"), "secret123");
    assert_eq!(validate_token("hsg_abc123"), "hsg_abc123");
    assert_eq!(parse_server_addr("192.168.1.10:8080"), ("192.168.1.10", 8080));
    assert_eq!(parse_server_addr("ingest.local:80"), ("ingest.local", 80));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn self_check_passes() {
        self_check();
    }

    #[test]
    #[should_panic(expected = "printable ASCII")]
    fn token_with_newline_rejected() {
        let _ = validate_token("hsg_abc\n");
    }

    #[test]
    #[should_panic(expected = "host:port")]
    fn missing_port_rejected() {
        let _ = parse_server_addr("192.168.1.10");
    }

    #[test]
    #[should_panic(expected = "<= 65535")]
    fn port_overflow_rejected() {
        let _ = parse_server_addr("192.168.1.10:70000");
    }
}
