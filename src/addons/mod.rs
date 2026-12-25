//! Addons: the HTTP addon protocol that every content source speaks.
//!
//! `{base}/{resource}/{type}/{id}.json`, or with extra arguments
//! `{base}/{resource}/{type}/{id}/{k=v&k2=v2}.json`.

pub mod types;

use crate::error::{Cause, NetworkError};
use serde::de::DeserializeOwned;
use types::*;
use std::sync::OnceLock;
use std::time::Duration;

pub const CINEMETA: &str = "https://v3-cinemeta.strem.io/manifest.json";
pub const OPENSUBTITLES: &str = "https://opensubtitles-v3.strem.io/manifest.json";
pub const WATCHHUB: &str = "https://watchhub.strem.io/manifest.json";
pub const COMMUNITY_CATALOG: &str = "https://api.strem.io/addonscollection.json";

/// Addons a new profile starts with.
pub const DEFAULT_ADDONS: &[&str] = &[CINEMETA, OPENSUBTITLES, WATCHHUB];

/// Why an addon (or the title index) gave nothing.
#[derive(Clone, Debug, PartialEq, thiserror::Error)]
pub enum AddonError {
    #[error("request failed: {0}")]
    Request(#[source] NetworkError),
    #[error("read failed: {0}")]
    Read(#[source] NetworkError),
    #[error("HTTP {0}")]
    Status(u16),
    #[error("invalid response: {0}")]
    Decode(Cause),
    #[error("not an addon manifest")]
    NotAManifest,
    #[error("no installed addon provides details for this item")]
    NoProvider,
    #[error("{addon} has no details for this item")]
    NoDetails { addon: String },
    /// One named addon's failure, where several were asked.
    #[error("{addon}: {error}")]
    Addon { addon: String, #[source] error: Box<AddonError> },
    #[error("the title index is empty")]
    NoTitles,
}

/// The HTTP client everything shares.
pub fn http() -> Result<&'static reqwest::Client, NetworkError> {
    static CLIENT: OnceLock<Result<reqwest::Client, NetworkError>> = OnceLock::new();
    CLIENT
        .get_or_init(|| {
            reqwest::Client::builder()
                .user_agent("Spoutpeak/0.1")
                .connect_timeout(Duration::from_secs(10))
                .timeout(Duration::from_secs(30))
                .build()
                .map_err(|error| NetworkError::Client(Cause::new(error)))
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Accepts addon install links, bare hosts, and HTTP URLs with or without
/// `manifest.json`. Install-link schemes are normalized to HTTPS.
pub fn normalize_transport_url(input: &str) -> Option<String> {
    let mut url = input.trim().to_owned();
    if url.is_empty() {
        return None;
    }
    if let Some((_, rest)) = url.split_once("://")
        .filter(|(scheme, _)| !matches!(*scheme, "http" | "https")) {
        url = format!("https://{rest}");
    } else if !url.starts_with("http://") && !url.starts_with("https://") {
        url = format!("https://{url}");
    }
    let (path, query) = match url.split_once('?') {
        Some((p, q)) => (p.to_owned(), Some(q.to_owned())),
        None => (url, None),
    };
    let mut path = path.trim_end_matches('/').to_owned();
    if !path.ends_with("manifest.json") {
        path.push_str("/manifest.json");
    }
    Some(match query {
        Some(q) => format!("{path}?{q}"),
        None => path,
    })
}

pub fn base_url(transport_url: &str) -> String {
    let path = transport_url.split('?').next().unwrap_or(transport_url);
    path.strip_suffix("/manifest.json")
        .unwrap_or(path)
        .trim_end_matches('/')
        .to_owned()
}

/// Where the addon's own configuration page lives.
pub fn configure_url(transport_url: &str) -> String {
    format!("{}/configure", base_url(transport_url))
}

pub fn resource_url(
    transport_url: &str,
    resource: &str,
    kind: &str,
    id: &str,
    extra: &[(String, String)],
) -> String {
    let base = base_url(transport_url);
    let query = transport_url
        .split_once('?')
        .map(|(_, q)| format!("?{q}"))
        .unwrap_or_default();
    let kind = urlencoding::encode(kind);
    let id = urlencoding::encode(id);
    if extra.is_empty() {
        format!("{base}/{resource}/{kind}/{id}.json{query}")
    } else {
        let extra = extra
            .iter()
            .map(|(k, v)| format!("{}={}", urlencoding::encode(k), urlencoding::encode(v)))
            .collect::<Vec<_>>()
            .join("&");
        format!("{base}/{resource}/{kind}/{id}/{extra}.json{query}")
    }
}

/// The body of a successful answer.
pub async fn get_bytes(url: &str) -> Result<Vec<u8>, AddonError> {
    let response =
        http().map_err(AddonError::Request)?.get(url).send().await.map_err(|e| AddonError::Request(e.into()))?;
    let status = response.status();
    if !status.is_success() {
        return Err(AddonError::Status(status.as_u16()));
    }
    let bytes = response.bytes().await.map_err(|e| AddonError::Read(e.into()))?;
    Ok(bytes.into())
}

pub async fn get_json<T: DeserializeOwned>(url: &str) -> Result<T, AddonError> {
    serde_json::from_slice(&get_bytes(url).await?).map_err(|e| AddonError::Decode(Cause::new(e)))
}

pub async fn fetch_manifest(transport_url: &str) -> Result<Descriptor, AddonError> {
    let manifest: Manifest = get_json(transport_url).await?;
    if manifest.id.is_empty() {
        return Err(AddonError::NotAManifest);
    }
    Ok(Descriptor {
        transport_url: transport_url.to_owned(),
        transport_name: None,
        manifest,
        flags: DescriptorFlags::default(),
    })
}

pub async fn catalog(
    addon: &Descriptor,
    kind: &str,
    id: &str,
    extra: &[(String, String)],
) -> Result<Vec<Meta>, AddonError> {
    let url = resource_url(&addon.transport_url, "catalog", kind, id, extra);
    let response: CatalogResponse = get_json(&url).await?;
    Ok(response
        .metas
        .into_iter()
        .filter(|m| m.id.is_some())
        .map(|mut m| {
            if m.kind.is_empty() {
                m.kind = kind.to_owned();
            }
            m
        })
        .collect())
}

/// Asks each capable addon in install order and returns the first meta.
pub async fn meta(addons: &[Descriptor], kind: &str, id: &str) -> Result<Meta, AddonError> {
    let mut last_error = AddonError::NoProvider;
    for addon in addons.iter().filter(|a| a.manifest.supports("meta", kind, id)) {
        let url = resource_url(&addon.transport_url, "meta", kind, id, &[]);
        match get_json::<MetaResponse>(&url).await {
            Ok(MetaResponse { meta: Some(mut meta) }) => {
                if meta.id.is_none() {
                    meta.id = Some(id.to_owned());
                }
                if meta.kind.is_empty() {
                    meta.kind = kind.to_owned();
                }
                return Ok(meta.normalized());
            }
            Ok(_) => last_error = AddonError::NoDetails { addon: addon.manifest.name.clone() },
            Err(error) => {
                last_error = AddonError::Addon { addon: addon.manifest.name.clone(), error: Box::new(error) };
            }
        }
    }
    Err(last_error)
}

pub async fn streams(addon: &Descriptor, kind: &str, video_id: &str) -> Result<Vec<Stream>, AddonError> {
    let url = resource_url(&addon.transport_url, "stream", kind, video_id, &[]);
    Ok(get_json::<StreamsResponse>(&url).await?.streams)
}

pub async fn subtitles(
    addon: &Descriptor,
    kind: &str,
    video_id: &str,
    extra: &[(String, String)],
) -> Result<Vec<Subtitle>, AddonError> {
    let url = resource_url(&addon.transport_url, "subtitles", kind, video_id, extra);
    Ok(get_json::<SubtitlesResponse>(&url).await?.subtitles)
}

/// The public community addon list shown under "Community addons".
pub async fn community_addons() -> Result<Vec<Descriptor>, AddonError> {
    get_json::<Vec<Descriptor>>(COMMUNITY_CATALOG).await
}

pub async fn default_addons() -> Vec<Descriptor> {
    let mut addons = Vec::new();
    for url in DEFAULT_ADDONS {
        if let Ok(mut addon) = fetch_manifest(url).await {
            addon.flags.official = true;
            addon.flags.protected = *url == CINEMETA;
            addons.push(addon);
        }
    }
    addons
}

/// A catalog request an installed addon can answer.
#[derive(Clone, Debug, PartialEq)]
pub struct CatalogRef {
    pub addon: Descriptor,
    pub catalog: ManifestCatalog,
}

impl CatalogRef {
    pub fn key(&self) -> String {
        format!(
            "{}|{}|{}",
            self.addon.transport_url, self.catalog.kind, self.catalog.id
        )
    }
    pub fn title(&self) -> String {
        let kind = &self.catalog.kind;
        let mut kind_label = kind.clone();
        if let Some(first) = kind_label.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
        format!("{} - {}", self.catalog.title(), kind_label)
    }
}

pub fn all_catalogs(addons: &[Descriptor]) -> Vec<CatalogRef> {
    addons
        .iter()
        .flat_map(|addon| {
            addon.manifest.catalogs.iter().map(move |catalog| CatalogRef {
                addon: addon.clone(),
                catalog: catalog.clone(),
            })
        })
        .collect()
}

#[cfg(test)]
mod transport_url_tests {
    use super::normalize_transport_url;

    #[test]
    fn install_links_and_bare_hosts_use_https_without_losing_configuration() {
        for input in ["addon://example.test/config?token=abc", "example.test/config?token=abc"] {
            assert_eq!(normalize_transport_url(input).as_deref(),
                Some("https://example.test/config/manifest.json?token=abc"));
        }
    }

    #[test]
    fn http_transports_and_existing_manifests_are_preserved() {
        for input in ["http://localhost:8080/manifest.json", "https://example.test/manifest.json?key=abc"] {
            assert_eq!(normalize_transport_url(input).as_deref(), Some(input));
        }
        assert_eq!(normalize_transport_url("  "), None);
    }
}
