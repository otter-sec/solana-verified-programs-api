//! Strongly-typed wrappers for fields that cross the request boundary.
//! `FromStr` does the validation; `Deserialize` plumbs it through serde so
//! request bodies and path extractors fail with 422 on bad input rather
//! than silently accepting it.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use solana_pubkey::Pubkey;
use std::fmt;
use std::str::FromStr;

fn deserialize_via_from_str<'de, D, T>(d: D) -> Result<T, D::Error>
where
    D: Deserializer<'de>,
    T: FromStr<Err = String>,
{
    let s = String::deserialize(d)?;
    T::from_str(&s).map_err(serde::de::Error::custom)
}

/// Validated Solana address. Used for program IDs, PDA signers, and any
/// other request-boundary pubkey field. Serializes as the base58 string;
/// stored in postgres as text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Address(pub Pubkey);

impl Address {
    pub fn as_pubkey(&self) -> &Pubkey {
        &self.0
    }
}

impl FromStr for Address {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            return Err("Public key cannot be empty".to_string());
        }
        Pubkey::from_str(s)
            .map(Address)
            .map_err(|e| format!("Invalid public key({}): {}", s, e))
    }
}

impl fmt::Display for Address {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for Address {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Address {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_via_from_str(d)
    }
}

impl sqlx::Type<sqlx::Postgres> for Address {
    fn type_info() -> sqlx::postgres::PgTypeInfo {
        <String as sqlx::Type<sqlx::Postgres>>::type_info()
    }
    fn compatible(ty: &sqlx::postgres::PgTypeInfo) -> bool {
        <String as sqlx::Type<sqlx::Postgres>>::compatible(ty)
    }
}

impl sqlx::Encode<'_, sqlx::Postgres> for Address {
    fn encode_by_ref(
        &self,
        buf: &mut sqlx::postgres::PgArgumentBuffer,
    ) -> Result<sqlx::encode::IsNull, sqlx::error::BoxDynError> {
        self.0.to_string().encode_by_ref(buf)
    }
}

impl sqlx::Decode<'_, sqlx::Postgres> for Address {
    fn decode(value: sqlx::postgres::PgValueRef<'_>) -> Result<Self, sqlx::error::BoxDynError> {
        let s = <String as sqlx::Decode<sqlx::Postgres>>::decode(value)?;
        Self::from_str(&s).map_err(Into::into)
    }
}

/// URL the API will POST verification results to. Only public `https://`
/// destinations are allowed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WebhookUrl(String);

pub(crate) fn is_public_ip(ip: std::net::IpAddr) -> bool {
    match ip {
        std::net::IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_broadcast()
                || ip.is_documentation()
                || a == 0
                || (a == 100 && (64..=127).contains(&b))
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && (b == 18 || b == 19))
                || a >= 240)
        }
        std::net::IpAddr::V6(ip) => {
            if let Some(v4) = ip.to_ipv4_mapped() {
                return is_public_ip(std::net::IpAddr::V4(v4));
            }
            let seg = ip.segments();
            // NAT64 and 6to4 can embed an IPv4 address.
            if seg[0] == 0x0064
                && seg[1] == 0xff9b
                && seg[2] == 0
                && seg[3] == 0
                && seg[4] == 0
                && seg[5] == 0
            {
                let v4 = std::net::Ipv4Addr::new(
                    (seg[6] >> 8) as u8,
                    seg[6] as u8,
                    (seg[7] >> 8) as u8,
                    seg[7] as u8,
                );
                return is_public_ip(std::net::IpAddr::V4(v4));
            }
            if seg[0] == 0x2002 {
                let v4 = std::net::Ipv4Addr::new(
                    (seg[1] >> 8) as u8,
                    seg[1] as u8,
                    (seg[2] >> 8) as u8,
                    seg[2] as u8,
                );
                return is_public_ip(std::net::IpAddr::V4(v4));
            }
            // IETF protocol assignments, 2001::/23, excluding globally reachable allocations.
            let protocol_assignment = seg[0] == 0x2001 && seg[1] < 0x0200;
            let public_protocol_assignment = ip
                == std::net::Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 1)
                || ip == std::net::Ipv6Addr::new(0x2001, 1, 0, 0, 0, 0, 0, 2)
                || seg[1] == 0x0003
                || (seg[1] == 0x0004 && seg[2] == 0x0112)
                || (0x0020..=0x003f).contains(&seg[1]);

            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || (protocol_assignment && !public_protocol_assignment)
                || (seg[0] == 0x2001 && seg[1] == 0x0db8)
                || (seg[0] == 0x2001 && seg[1] == 0x0002 && seg[2] == 0)
                || (seg[0] == 0x3fff && (seg[1] & 0xf000) == 0)
                || (seg[0] & 0xe000) != 0x2000)
        }
    }
}

fn is_blocked_hostname(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || host.ends_with(".local")
        || host.ends_with(".internal")
        || !host.contains('.')
}

impl WebhookUrl {
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl FromStr for WebhookUrl {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.trim().is_empty() {
            return Err("URL cannot be empty".to_string());
        }
        let url = reqwest::Url::parse(s).map_err(|e| format!("Invalid URL: {}", e))?;
        let host = url
            .host_str()
            .filter(|h| !h.is_empty())
            .ok_or_else(|| "URL must have a valid host".to_string())?;
        if url.scheme() != "https" {
            return Err("URL must use https".to_string());
        }
        let bare_host = host.trim_start_matches('[').trim_end_matches(']');
        if let Ok(ip) = bare_host.parse::<std::net::IpAddr>() {
            if !is_public_ip(ip) {
                return Err("URL must point to a public address".to_string());
            }
        } else if is_blocked_hostname(bare_host) {
            return Err("URL must point to a public host".to_string());
        }
        Ok(WebhookUrl(s.trim().to_string()))
    }
}

impl fmt::Display for WebhookUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.0.fmt(f)
    }
}

impl Serialize for WebhookUrl {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for WebhookUrl {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        deserialize_via_from_str(d)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn program_id_parses_via_serde() {
        let p: Address =
            serde_json::from_str("\"verifycLy8mB96wd9wqq3WDXQwM4oU6r42Th37Db9fC\"").unwrap();
        assert_eq!(p.to_string(), "verifycLy8mB96wd9wqq3WDXQwM4oU6r42Th37Db9fC");
        assert!(serde_json::from_str::<Address>("\"\"").is_err());
        assert!(serde_json::from_str::<Address>("\"bad\"").is_err());
    }

    #[test]
    fn address_rejects_empty_and_bad() {
        assert!(Address::from_str("").is_err());
        assert!(Address::from_str("12345678901234567890123456789012345678901").is_err());
        assert!(Address::from_str("verifycLy8mB96wd9wqq3WDXQwM4oU6r42Th37Db9fC").is_ok());
    }

    #[test]
    fn webhook_url_validation() {
        assert!(WebhookUrl::from_str("https://github.com/solana-labs/solana").is_ok());
        assert!(WebhookUrl::from_str("http://github.com/solana-labs/solana").is_err());
        assert!(WebhookUrl::from_str("http://localhost:3000/callback").is_err());
        assert!(WebhookUrl::from_str("http://127.0.0.1/callback").is_err());
        assert!(WebhookUrl::from_str("https://localhost/callback").is_err());
        assert!(WebhookUrl::from_str("https://localhost./callback").is_err());
        assert!(WebhookUrl::from_str("https://127.0.0.1:2375/build").is_err());
        assert!(WebhookUrl::from_str("https://127.1/callback").is_err());
        assert!(WebhookUrl::from_str("https://[::1]/callback").is_err());
        assert!(WebhookUrl::from_str("https://[::ffff:127.0.0.1]/callback").is_err());
        assert!(WebhookUrl::from_str("https://10.0.0.1/callback").is_err());
        assert!(WebhookUrl::from_str("https://172.16.0.1/callback").is_err());
        assert!(WebhookUrl::from_str("https://192.168.1.1/callback").is_err());
        assert!(WebhookUrl::from_str("https://169.254.169.254/").is_err());
        assert!(WebhookUrl::from_str("https://100.64.0.1/").is_err());
        assert!(WebhookUrl::from_str("https://0.0.0.0/").is_err());
        assert!(WebhookUrl::from_str("https://service.internal/callback").is_err());
        assert!(WebhookUrl::from_str("https://kubernetes/callback").is_err());
        assert!(WebhookUrl::from_str("https://8.8.8.8/callback").is_ok());
        assert!(WebhookUrl::from_str("https://[2606:4700:4700::1111]/callback").is_ok());
        assert!(!is_public_ip("::ffff:10.0.0.1".parse().unwrap()));
        assert!(!is_public_ip("fc00::1".parse().unwrap()));
        assert!(!is_public_ip("fe80::1".parse().unwrap()));
        assert!(is_public_ip("1.1.1.1".parse().unwrap()));
        assert!(is_public_ip("64:ff9b::808:808".parse().unwrap()));
        assert!(!is_public_ip("64:ff9b::7f00:1".parse().unwrap()));
        assert!(!is_public_ip("64:ff9b::a00:1".parse().unwrap()));
        assert!(!is_public_ip("64:ff9b:1::808:808".parse().unwrap()));
        assert!(!is_public_ip("2001:2::1".parse().unwrap()));
        assert!(!is_public_ip("2001:100::1".parse().unwrap()));
        assert!(!is_public_ip("2001::1".parse().unwrap()));
        assert!(!is_public_ip("2001:1::3".parse().unwrap()));
        assert!(!is_public_ip("2001:10::1".parse().unwrap()));
        assert!(!is_public_ip("2001:1ff::1".parse().unwrap()));
        assert!(is_public_ip("2001:1::1".parse().unwrap()));
        assert!(is_public_ip("2001:1::2".parse().unwrap()));
        assert!(is_public_ip("2001:3::1".parse().unwrap()));
        assert!(is_public_ip("2001:4:112::1".parse().unwrap()));
        assert!(is_public_ip("2001:20::1".parse().unwrap()));
        assert!(is_public_ip("2001:30::1".parse().unwrap()));
        assert!(is_public_ip("2001:200::1".parse().unwrap()));
        assert!(WebhookUrl::from_str("https://[2001:100::1]/callback").is_err());
        assert!(!is_public_ip("3fff::1".parse().unwrap()));
        assert!(!is_public_ip("3fff:fff::1".parse().unwrap()));
        assert!(is_public_ip("3fff:1000::1".parse().unwrap()));
        assert!(is_public_ip("2606:4700:4700::1111".parse().unwrap()));
        assert!(WebhookUrl::from_str("https://[64:ff9b::808:808]/callback").is_ok());
        assert!(WebhookUrl::from_str("https://[64:ff9b::7f00:1]/callback").is_err());
        assert!(WebhookUrl::from_str("https://[2001:2::1]/callback").is_err());
        assert!(WebhookUrl::from_str("https://[3fff::1]/callback").is_err());
        assert!(WebhookUrl::from_str("ftp://github.com/solana-labs/solana").is_err());
        assert!(WebhookUrl::from_str("github.com/solana-labs/solana").is_err());
        assert!(WebhookUrl::from_str("").is_err());
    }
}
