use serde::{Deserialize, Serialize};

/// Lets an extension's web view pages load from a host: declared in the manifest with the
/// host the pages use, and granted in settings with that host or `*`.
#[derive(Debug, PartialEq, Eq, Clone, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub struct WebviewNetworkCapability {
    pub host: String,
}

impl WebviewNetworkCapability {
    /// Returns whether the capability allows loading from `host`.
    pub fn allows(&self, host: &str) -> bool {
        self.host == "*" || self.host.eq_ignore_ascii_case(host)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_allows() {
        let any = WebviewNetworkCapability { host: "*".into() };
        assert!(any.allows("cdn.example.com"));
        let one = WebviewNetworkCapability {
            host: "cdn.example.com".into(),
        };
        assert!(one.allows("CDN.example.com"));
        assert!(!one.allows("example.com"));
    }
}
