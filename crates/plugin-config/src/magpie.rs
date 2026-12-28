//! Magpie address selection is independent of connectivity and model discovery.
use miumiu_core::llm::SecretString;
use serde::{Deserialize, Serialize};
use std::{fmt, fs, io, path::PathBuf};
use url::Url;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct MagpieConfig {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_url: Option<GatewayUrl>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key: Option<SecretString>,
}

impl MagpieConfig {
    pub fn is_empty(&self) -> bool {
        self.base_url.is_none() && self.api_key.is_none()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "String")]
pub struct GatewayUrl(String);

impl GatewayUrl {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let raw = raw.trim();
        let address = if raw.contains("://") {
            raw.to_owned()
        } else {
            format!("http://{raw}")
        };
        let authority = address
            .split_once("://")
            .unwrap()
            .1
            .split(['/', '?', '#'])
            .next()
            .unwrap();
        if authority.is_empty()
            || authority.contains('@')
            || raw.contains('\\')
            || raw.chars().any(char::is_control)
        {
            return Err("expected a gateway address with a host and no credentials".into());
        }
        let url = Url::parse(&address).map_err(|e| e.to_string())?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.has_host()
            || !url.username().is_empty()
            || url.password().is_some()
            || url.query().is_some()
            || url.fragment().is_some()
        {
            return Err(
                "expected an HTTP(S) gateway without credentials, query or fragment".into(),
            );
        }
        let path = url.path().trim_end_matches('/');
        let prefix = path
            .strip_suffix("/v1")
            .unwrap_or(path)
            .trim_end_matches('/');
        Ok(Self(format!(
            "{}{}",
            &url[..url::Position::BeforePath],
            prefix
        )))
    }

    /// Canonical destination identity for session continuity: loopback hosts
    /// (`localhost`, `127.0.0.1`, `[::1]`) collapse to a port-agnostic loopback
    /// identity so local Magpie port restarts preserve open sessions, while any
    /// scheme, path prefix, or non-loopback host/port change is distinct.
    pub fn session_identity(&self) -> String {
        let parsed = Url::parse(&self.0).expect("GatewayUrl is always a valid HTTP(S) URL");
        let loopback = match parsed.host() {
            Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
            Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
            Some(url::Host::Domain(domain)) => domain.eq_ignore_ascii_case("localhost"),
            None => false,
        };
        if loopback {
            let path = parsed.path().trim_end_matches('/');
            format!("{}://loopback{path}", parsed.scheme())
        } else {
            self.0.clone()
        }
    }
}

impl TryFrom<String> for GatewayUrl {
    type Error = String;
    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl fmt::Display for GatewayUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum GatewaySource {
    Configured,
    Environment,
    GatewayFile,
    Default,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Located {
    pub url: GatewayUrl,
    pub source: GatewaySource,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocateError {
    pub source: GatewaySource,
    pub reason: String,
}

#[derive(Clone)]
pub struct MagpieLocator {
    env_addr: Option<String>,
    gateway_file: Option<PathBuf>,
}

impl MagpieLocator {
    pub fn new(env_addr: Option<String>, gateway_file: Option<PathBuf>) -> Self {
        Self {
            env_addr,
            gateway_file,
        }
    }

    pub fn from_environment() -> Self {
        Self::new(
            std::env::var_os("MAGPIE_ADDR").map(|s| s.to_string_lossy().into_owned()),
            dirs::home_dir().map(|h| h.join(".config/magpie/gateway.json")),
        )
    }

    pub fn locate(&self, configured: Option<&GatewayUrl>) -> Result<Located, LocateError> {
        use GatewaySource::*;
        if let Some(url) = configured {
            return Ok(Located {
                url: url.clone(),
                source: Configured,
            });
        }
        if let Some(raw) = self.env_addr.as_deref().filter(|s| !s.trim().is_empty()) {
            let url = GatewayUrl::parse(raw).map_err(|reason| LocateError {
                source: Environment,
                reason,
            })?;
            return Ok(Located {
                url,
                source: Environment,
            });
        }
        if let Some(path) = &self.gateway_file {
            if let Some(url) = read_gateway(path).map_err(|reason| LocateError {
                source: GatewayFile,
                reason,
            })? {
                return Ok(Located {
                    url,
                    source: GatewayFile,
                });
            }
        }
        Ok(Located {
            url: GatewayUrl::parse("http://127.0.0.1:3425").expect("valid loopback address"),
            source: Default,
        })
    }
}

fn read_gateway(path: &std::path::Path) -> Result<Option<GatewayUrl>, String> {
    #[derive(Deserialize)]
    struct File {
        addr: GatewayUrl,
    }
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.to_string()),
    };
    serde_json::from_slice::<File>(&bytes)
        .map(|file| Some(file.addr))
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use GatewaySource::*;

    #[test]
    fn gateway_urls_round_trip_and_reject_ambiguous_destinations() {
        for (raw, normalized) in [
            (" 192.168.1.5:3425/ ", "http://192.168.1.5:3425"),
            ("https://EXAMPLE.org/team/v1///", "https://example.org/team"),
            ("[::1]:1234/service", "http://[::1]:1234/service"),
            ("v1", "http://v1"),
        ] {
            let config: MagpieConfig =
                serde_json::from_value(serde_json::json!({"baseUrl": raw})).unwrap();
            assert_eq!(serde_json::to_value(config).unwrap()["baseUrl"], normalized);
        }
        for raw in [
            "",
            "  ",
            "/foo",
            "http://",
            "http:///path",
            "ftp://a",
            "user:pass@host",
            "http://@host",
            "a?b",
            "a#c",
            "a:bad",
        ] {
            assert!(GatewayUrl::parse(raw).is_err(), "{raw}");
        }
        assert!(serde_json::from_str::<MagpieConfig>(r#"{"secret":"bad"}"#).is_err());
    }

    #[test]
    fn session_identity_ignores_loopback_ports_but_distinguishes_hosts_and_paths() {
        let id = |raw| GatewayUrl::parse(raw).unwrap().session_identity();
        assert_eq!(id("127.0.0.1:3425"), "http://loopback");
        assert_eq!(id("127.0.0.1:4100"), id("127.0.0.1:3425"));
        assert_eq!(id("localhost:9999"), id("127.0.0.1:3425"));
        assert_eq!(id("[::1]:3425"), id("127.0.0.1:3425"));

        assert_ne!(id("https://127.0.0.1:3425"), id("127.0.0.1:3425"));
        assert_ne!(id("127.0.0.1:3425/proxy"), id("127.0.0.1:3425"));
        assert_ne!(id("192.168.1.5:3425"), id("127.0.0.1:3425"));
        assert_ne!(id("192.168.1.5:3426"), id("192.168.1.5:3425"));
        assert_ne!(
            id("https://gateway.example/a"),
            id("https://gateway.example/b")
        );
    }

    #[test]
    fn first_present_address_wins_and_invalid_sources_stop_resolution() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("gateway.json");
        let locator = |raw: &str| MagpieLocator::new(Some(raw.into()), Some(path.clone()));
        let default = locator(" ").locate(None).unwrap();
        assert_eq!(default.source, Default);
        assert_eq!(default.url.to_string(), "http://127.0.0.1:3425");
        for bad in ["!", "{}", r#"{"addr":"ftp://invalid"}"#] {
            fs::write(&path, bad).unwrap();
            assert_eq!(locator("").locate(None).unwrap_err().source, GatewayFile);
        }
        fs::write(&path, r#"{"addr":"localhost:1234","pid":3}"#).unwrap();
        assert_eq!(locator("").locate(None).unwrap().source, GatewayFile);
        assert_eq!(
            locator("localhost:2").locate(None).unwrap().source,
            Environment
        );
        assert_eq!(
            locator("bad:port").locate(None).unwrap_err().source,
            Environment
        );
        assert_eq!(
            locator("bad:port")
                .locate(Some(&default.url))
                .unwrap()
                .source,
            Configured
        );
    }
}
