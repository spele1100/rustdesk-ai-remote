//! Pure-Rust Wake-on-LAN (WOL) magic packet sender (zero external crates).

use std::net::UdpSocket;

/// Parse a MAC address like `AA:BB:CC:DD:EE:FF` or `AA-BB-CC-DD-EE-FF` into 6 bytes.
pub fn parse_mac(mac: &str) -> Result<[u8; 6], String> {
    let parts: Vec<&str> = mac.trim().split([':', '-']).collect();
    if parts.len() != 6 {
        return Err("MAC address must have 6 hex octets separated by ':' or '-'".into());
    }
    let mut out = [0u8; 6];
    for (i, part) in parts.iter().enumerate() {
        if part.len() != 2 {
            return Err(format!("invalid MAC octet '{part}'"));
        }
        out[i] = u8::from_str_radix(part, 16).map_err(|_| format!("invalid hex octet '{part}'"))?;
    }
    Ok(out)
}

/// Build the 102-byte Wake-on-LAN magic packet (`6x 0xFF` + `16x MAC`).
pub fn magic_packet(mac: [u8; 6]) -> [u8; 102] {
    let mut pkt = [0u8; 102];
    pkt[..6].fill(0xFF);
    for i in 0..16 {
        let start = 6 + i * 6;
        pkt[start..start + 6].copy_from_slice(&mac);
    }
    pkt
}

/// Send a Wake-on-LAN magic packet via UDP broadcast (default `255.255.255.255:9`).
/// Strictly validates `broadcast_addr` as an IPv4 `ip:port` on port 7 or 9 (no DNS lookups, no loopback).
pub fn send_wol(mac_str: &str, broadcast_addr: Option<&str>) -> Result<(), String> {
    let mac = parse_mac(mac_str)?;
    let pkt = magic_packet(mac);
    let target_str = broadcast_addr.unwrap_or("255.255.255.255:9");
    let target: std::net::SocketAddrV4 = target_str
        .parse()
        .map_err(|_| format!("invalid WOL broadcast address '{target_str}'; expected IPv4 ip:port (e.g. 255.255.255.255:9)"))?;
    if !matches!(target.port(), 7 | 9) {
        return Err(format!("WOL port must be 7 or 9 (got {})", target.port()));
    }
    if target.ip().is_loopback() || target.ip().is_unspecified() {
        return Err(format!("WOL broadcast address '{}' cannot be loopback or unspecified", target.ip()));
    }
    let sock = UdpSocket::bind("0.0.0.0:0").map_err(|e| format!("WOL bind failed: {e}"))?;
    sock.set_broadcast(true).map_err(|e| format!("WOL set_broadcast failed: {e}"))?;
    sock.send_to(&pkt, target).map_err(|e| format!("WOL send failed: {e}"))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mac_parsing_and_magic_packet() {
        let mac = parse_mac("AA:bb:CC:dd:EE:01").unwrap();
        assert_eq!(mac, [0xAA, 0xBB, 0xCC, 0xDD, 0xEE, 0x01]);
        assert_eq!(parse_mac("aa-bb-cc-dd-ee-01").unwrap(), mac);
        assert!(parse_mac("not-a-mac").is_err());
        let pkt = magic_packet(mac);
        assert_eq!(&pkt[..6], &[0xFF; 6]);
        assert_eq!(&pkt[6..12], &mac);
        assert_eq!(&pkt[96..102], &mac);
        // Reject loopback, non-WOL ports, and DNS hostnames.
        assert!(send_wol("AA:bb:CC:dd:EE:01", Some("127.0.0.1:9")).is_err());
        assert!(send_wol("AA:bb:CC:dd:EE:01", Some("255.255.255.255:80")).is_err());
        assert!(send_wol("AA:bb:CC:dd:EE:01", Some("example.com:9")).is_err());
    }
}
