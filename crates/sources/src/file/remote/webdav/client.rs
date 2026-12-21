use parking_lot::Mutex;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use digest_auth::{AuthContext, HttpMethod, Qop, WwwAuthenticateHeader};
use futures_util::TryStreamExt;
use reqwest::{
    Client, Method, Response, StatusCode,
    header::{self, HeaderMap, HeaderName, HeaderValue},
};
use serde::Deserialize;
use tokio::io::BufReader;
use tokio_util::io::{ReaderStream, StreamReader};
use url::Url;

use super::dav;
use crate::{SourceError, SourceResult};

#[cfg(test)]
mod pcloud_tests {
    use super::*;
    use wiremock::{
        Mock, MockServer, ResponseTemplate,
        matchers::{header, method, path, query_param},
    };

    #[tokio::test]
    async fn pcloud_lists_authenticated_folder_contents_as_file_entries() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/listfolder"))
            .and(query_param("path", "/Music"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": 0,
                "metadata": {
                    "name": "Music",
                    "isfolder": true,
                    "contents": [
                        {"name": "Track One.flac", "isfolder": false, "size": 2048, "fileid": 41, "hash": 5380817599554757000u64, "modified": "Wed, 02 Oct 2013 13:23:19 +0000"},
                        {"name": "Albums", "isfolder": true, "folderid": 42}
                    ]
                }
            })))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/stat"))
            .and(query_param("path", "/Music"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": 0,
                "metadata": {"name": "Music", "isfolder": true, "folderid": 40}
            })))
            .mount(&server)
            .await;

        let mut client = WebDavClient::new(
            Url::parse("https://pcloud.invalid/").unwrap(),
            Authentication::Anonymous,
            HeaderMap::new(),
            false,
            None,
        )
        .unwrap();
        client.pcloud = Some(PCloudApi {
            base_url: Url::parse(&format!("{}/", server.uri())).unwrap(),
            token: "test-token".into(),
        });
        let folder = client.root().join("Music/").unwrap();
        let mut entries = Vec::new();
        client
            .list(&folder, 1, |entry| {
                entries.push(entry);
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].size, Some(2048));
        assert_eq!(entries[0].native_id.as_deref(), Some("pcloud:41"));
        assert_eq!(entries[0].etag.as_deref(), Some("5380817599554757000"));
        assert!(entries[0].modified.is_some());
        assert_eq!(
            entries[0].href,
            "https://pcloud.invalid/Music/Track%20One.flac"
        );
        assert!(entries[1].directory);
        let stat = client.stat(&folder).await.unwrap();
        assert!(stat.directory);
        assert_eq!(stat.href, folder.as_str());
    }

    #[tokio::test]
    async fn pcloud_uses_root_folder_id_for_root_stat_and_listing() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/listfolder"))
            .and(query_param("folderid", "0"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": 0,
                "metadata": {
                    "name": "/",
                    "isfolder": true,
                    "folderid": 0,
                    "contents": [{"name": "Music", "isfolder": true, "folderid": 42}]
                }
            })))
            .expect(2)
            .mount(&server)
            .await;

        let mut client = WebDavClient::new(
            Url::parse("https://pcloud.invalid/").unwrap(),
            Authentication::Anonymous,
            HeaderMap::new(),
            false,
            None,
        )
        .unwrap();
        client.pcloud = Some(PCloudApi {
            base_url: Url::parse(&format!("{}/", server.uri())).unwrap(),
            token: "test-token".into(),
        });

        let root = client.root().clone();
        let mut root_entry = None;
        client
            .list(&root, 0, |entry| {
                root_entry = Some(entry);
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        assert!(root_entry.unwrap().directory);

        let mut entries = Vec::new();
        client
            .list(&root, 1, |entry| {
                entries.push(entry);
                std::future::ready(Ok(()))
            })
            .await
            .unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].native_id.as_deref(), Some("pcloud:42"));
    }

    #[tokio::test]
    async fn pcloud_requests_an_authenticated_download_link() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/getfilelink"))
            .and(query_param("path", "/Music/Track One.flac"))
            .and(header("authorization", "Bearer test-token"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "result": 0,
                "hosts": ["c63.pcloud.com"],
                "path": "/hash/Track%20One.flac"
            })))
            .mount(&server)
            .await;

        let mut client = WebDavClient::new(
            Url::parse("https://pcloud.invalid/").unwrap(),
            Authentication::Anonymous,
            HeaderMap::new(),
            false,
            None,
        )
        .unwrap();
        client.pcloud = Some(PCloudApi {
            base_url: Url::parse(&format!("{}/", server.uri())).unwrap(),
            token: "test-token".into(),
        });
        let link = client
            .pcloud_stream_link("/Music/Track One.flac")
            .await
            .unwrap();
        assert_eq!(link.hosts, ["c63.pcloud.com"]);
        assert_eq!(link.path, "/hash/Track%20One.flac");
    }
}

pub(crate) fn custom_headers(values: &[crate::FileHeader]) -> SourceResult<HeaderMap> {
    let mut headers = HeaderMap::new();
    for crate::FileHeader { name, value } in values {
        headers.insert(
            HeaderName::from_bytes(name.as_bytes())
                .map_err(|_| SourceError::InvalidConfig("Invalid HTTP header name".into()))?,
            HeaderValue::from_str(value)
                .map_err(|_| SourceError::InvalidConfig("Invalid HTTP header value".into()))?,
        );
    }
    Ok(headers)
}

fn valid_pcloud_content_host(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    (host == "pcloud.com" || host.ends_with(".pcloud.com"))
        && host.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'.' || byte == b'-'
        })
}

fn json_id(value: serde_json::Value) -> String {
    match value {
        serde_json::Value::String(value) => value,
        serde_json::Value::Number(value) => value.to_string(),
        _ => String::new(),
    }
}

fn map_status(status: StatusCode, message: &str) -> SourceError {
    match status {
        StatusCode::NOT_FOUND => SourceError::NotFound,
        StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN => {
            SourceError::Auth("pCloud access token was rejected".into())
        }
        status => SourceError::Server {
            status: status.as_u16(),
            message: message.into(),
        },
    }
}

pub(crate) enum Authentication {
    Anonymous,
    Password { username: String, password: String },
    Bearer(String),
}

pub(crate) struct WebDavClient {
    http: Client,
    root: Url,
    authentication: Authentication,
    headers: HeaderMap,
    digest: Mutex<Option<WwwAuthenticateHeader>>,
    failed: AtomicBool,
    pcloud: Option<PCloudApi>,
}

struct PCloudApi {
    base_url: Url,
    token: String,
}

#[derive(Deserialize)]
struct PCloudResponse {
    result: i32,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    metadata: Option<PCloudMetadata>,
}

#[derive(Deserialize)]
struct PCloudMetadata {
    #[serde(default)]
    name: String,
    #[serde(default)]
    isfolder: bool,
    #[serde(default)]
    size: Option<u64>,
    #[serde(default)]
    modified: Option<serde_json::Value>,
    #[serde(default)]
    hash: Option<serde_json::Value>,
    #[serde(default)]
    fileid: Option<serde_json::Value>,
    #[serde(default)]
    folderid: Option<serde_json::Value>,
    #[serde(default)]
    contents: Vec<PCloudMetadata>,
}

#[derive(Deserialize)]
struct PCloudLink {
    result: i32,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    hosts: Vec<String>,
    path: String,
}

pub(crate) enum Body<'a> {
    Empty,
    Bytes(&'a [u8]),
    File(&'a Path),
}

impl WebDavClient {
    pub fn new(
        mut root: Url,
        authentication: Authentication,
        headers: HeaderMap,
        trust_invalid_certificate: bool,
        certificate_pem: Option<&[u8]>,
    ) -> SourceResult<Self> {
        if !matches!(root.scheme(), "http" | "https")
            || root.host_str().is_none()
            || !root.username().is_empty()
            || root.password().is_some()
            || root.fragment().is_some()
        {
            return Err(SourceError::InvalidConfig(
                "WebDAV requires an HTTP(S) collection URL and separate credentials".into(),
            ));
        }
        if !root.path().ends_with('/') {
            root.path_segments_mut()
                .map_err(|_| SourceError::InvalidConfig("Invalid WebDAV collection URL".into()))?
                .push("");
        }
        canonical_path(&mut root);
        let mut http = Client::builder()
            .user_agent(concat!("Rufin/", env!("CARGO_PKG_VERSION")))
            .connect_timeout(Duration::from_secs(20))
            .read_timeout(Duration::from_secs(30))
            .danger_accept_invalid_certs(trust_invalid_certificate)
            .redirect(reqwest::redirect::Policy::custom(|attempt| {
                let from = attempt.previous().first();
                if from.is_some_and(|from| from.origin() != attempt.url().origin()) {
                    attempt.error("WebDAV redirected outside the configured server")
                } else if attempt.previous().len() >= 10 {
                    attempt.error("Too many WebDAV redirects")
                } else {
                    attempt.follow()
                }
            }));
        if let Some(pem) = certificate_pem {
            let certificates = reqwest::Certificate::from_pem_bundle(pem)
                .map_err(|e| SourceError::Tls(e.to_string()))?;
            if certificates.is_empty() {
                return Err(SourceError::Tls(
                    "The certificate file contains no PEM certificates".into(),
                ));
            }
            for certificate in certificates {
                http = http.add_root_certificate(certificate);
            }
        }
        let http = http.build().map_err(network_error)?;
        Ok(Self {
            http,
            root,
            authentication,
            headers,
            digest: Mutex::new(None),
            failed: AtomicBool::new(false),
            pcloud: None,
        })
    }

    pub fn pcloud(host: &str, token: String) -> SourceResult<Self> {
        if !matches!(host, "api.pcloud.com" | "eapi.pcloud.com") {
            return Err(SourceError::InvalidConfig(
                "Unsupported pCloud API region".into(),
            ));
        }
        let mut client = Self::new(
            Url::parse("https://pcloud.invalid/").unwrap(),
            Authentication::Anonymous,
            HeaderMap::new(),
            false,
            None,
        )?;
        client.pcloud = Some(PCloudApi {
            base_url: Url::parse(&format!("https://{host}/")).unwrap(),
            token,
        });
        Ok(client)
    }

    pub fn root(&self) -> &Url {
        &self.root
    }

    pub fn recursive_etags(&self) -> bool {
        // Nextcloud's file collections propagate child changes to ancestor ETags.
        self.root.path().contains("/remote.php/dav/files/")
            || self.root.path().contains("/remote.php/webdav/")
            || self.root.path().contains("/public.php/dav/files/")
    }

    pub fn is_disconnected(&self) -> bool {
        self.failed.load(Ordering::Relaxed)
    }

    pub fn resolve_href(&self, collection: &Url, href: &str) -> SourceResult<Url> {
        let mut url = collection
            .join(href)
            .map_err(|e| SourceError::Other(e.to_string()))?;
        canonical_path(&mut url);
        let root = self.root.path().trim_end_matches('/');
        if url.origin() != self.root.origin()
            || !(url.path() == root
                || url
                    .path()
                    .strip_prefix(root)
                    .is_some_and(|rest| rest.starts_with('/')))
            || !url.username().is_empty()
            || url.password().is_some()
        {
            return Err(SourceError::InvalidRequest(
                "WebDAV path is outside the configured collection",
            ));
        }
        Ok(url)
    }

    pub async fn list<F: std::future::Future<Output = SourceResult<()>>>(
        &self,
        url: &Url,
        depth: u8,
        mut accept: impl FnMut(dav::Entry) -> F,
    ) -> SourceResult<()> {
        if self.pcloud.is_some() {
            let path = self.pcloud_path(url)?;
            // pCloud full paths must not have a trailing slash; identify the root by its stable ID.
            let response = if path == "/" {
                self.pcloud_request("listfolder", &path).await?
            } else if depth == 0 {
                self.pcloud_request("stat", &path).await?
            } else {
                self.pcloud_request("listfolder", &path).await?
            };
            let metadata = response
                .metadata
                .ok_or_else(|| SourceError::Other("pCloud returned no file metadata".into()))?;
            if depth == 0 {
                let mut entry = self.pcloud_entry(url, metadata)?;
                entry.href = url.as_str().to_owned();
                accept(entry).await?;
            } else {
                for child in metadata.contents {
                    accept(self.pcloud_entry(url, child)?).await?;
                }
            }
            return Ok(());
        }
        const PROPERTIES: &[u8] = br#"<?xml version="1.0"?><d:propfind xmlns:d="DAV:" xmlns:o="http://owncloud.org/ns"><d:prop><d:resourcetype/><d:getcontentlength/><d:getlastmodified/><d:getetag/><d:resource-id/><o:id/><o:fileid/><o:permissions/></d:prop></d:propfind>"#;
        let mut headers = xml_headers();
        headers.insert(
            "Depth",
            HeaderValue::from_static(if depth == 0 { "0" } else { "1" }),
        );
        let response = self
            .request(
                Method::from_bytes(b"PROPFIND").unwrap(),
                url,
                headers,
                Body::Bytes(PROPERTIES),
            )
            .await?;
        require_status(&response, &[StatusCode::MULTI_STATUS])?;
        let stream = response.bytes_stream().map_err(std::io::Error::other);
        dav::parse(BufReader::new(StreamReader::new(stream)), accept).await?;
        Ok(())
    }

    pub async fn stat(&self, url: &Url) -> SourceResult<dav::Entry> {
        let mut found = None;
        self.list(url, 0, |entry: dav::Entry| {
            std::future::ready((|| {
                let location = self.resolve_href(url, &entry.href)?;
                if location.path().trim_end_matches('/') != url.path().trim_end_matches('/') {
                    return Ok(());
                }
                if let Some(status) = entry.status.filter(|status| !(200..300).contains(status)) {
                    return Err(match status {
                        404 => SourceError::NotFound,
                        401 => SourceError::Auth("WebDAV credentials were rejected".into()),
                        status => SourceError::Server {
                            status,
                            message: "Could not inspect WebDAV file".into(),
                        },
                    });
                }
                found = Some(entry);
                Ok(())
            })())
        })
        .await?;
        found.ok_or(SourceError::NotFound)
    }

    /// A short exclusive write lock, when the server implements DAV locking.
    pub async fn lock(&self, url: &Url, revision: Option<&str>) -> SourceResult<Option<String>> {
        if self.pcloud.is_some() {
            return Err(SourceError::InvalidRequest("pCloud source is read-only"));
        }
        let mut headers = xml_headers();
        if let Some(etag) = revision.filter(|etag| etag.starts_with('"')) {
            headers.insert(header::IF_MATCH, value(etag)?);
        }
        headers.insert("Depth", HeaderValue::from_static("0"));
        headers.insert("Timeout", HeaderValue::from_static("Second-600"));
        let body = br#"<?xml version="1.0"?><d:lockinfo xmlns:d="DAV:"><d:lockscope><d:exclusive/></d:lockscope><d:locktype><d:write/></d:locktype><d:owner>Rufin</d:owner></d:lockinfo>"#;
        let response = self
            .request(
                Method::from_bytes(b"LOCK").unwrap(),
                url,
                headers,
                Body::Bytes(body),
            )
            .await?;
        if matches!(
            response.status(),
            StatusCode::METHOD_NOT_ALLOWED | StatusCode::NOT_IMPLEMENTED
        ) {
            return Ok(None);
        }
        require_status(&response, &[StatusCode::OK, StatusCode::CREATED])?;
        response
            .headers()
            .get("Lock-Token")
            .and_then(|h| h.to_str().ok())
            .map(str::to_owned)
            .map(Some)
            .ok_or_else(|| SourceError::Other("WebDAV lock response is missing its token".into()))
    }

    pub async fn unlock(&self, url: &Url, token: &str) -> SourceResult<()> {
        if self.pcloud.is_some() {
            return Err(SourceError::InvalidRequest("pCloud source is read-only"));
        }
        let mut headers = HeaderMap::new();
        headers.insert("Lock-Token", value(token)?);
        let response = self
            .request(
                Method::from_bytes(b"UNLOCK").unwrap(),
                url,
                headers,
                Body::Empty,
            )
            .await?;
        require_status(&response, &[StatusCode::NO_CONTENT])
    }

    pub async fn read(
        &self,
        url: &Url,
        range: Option<(u64, u64)>,
        validator: Option<&str>,
    ) -> SourceResult<Response> {
        if self.pcloud.is_some() {
            let path = self.pcloud_path(url)?;
            let link = self.pcloud_stream_link(&path).await?;
            let host = link
                .hosts
                .iter()
                .find(|host| valid_pcloud_content_host(host))
                .ok_or_else(|| SourceError::Other("pCloud returned no valid stream host".into()))?;
            let target = if link.path.starts_with("https://") {
                Url::parse(&link.path).map_err(|error| SourceError::Other(error.to_string()))?
            } else {
                Url::parse(&format!("https://{host}/"))
                    .and_then(|base| base.join(&link.path))
                    .map_err(|error| SourceError::Other(error.to_string()))?
            };
            if target.scheme() != "https"
                || target
                    .host_str()
                    .is_none_or(|host| !valid_pcloud_content_host(host))
            {
                return Err(SourceError::Other(
                    "pCloud returned an unsafe stream URL".into(),
                ));
            }
            let mut request = self.http.get(target);
            if let Some((start, end)) = range {
                request = request.header(header::RANGE, format!("bytes={start}-{end}"));
            }
            let response = request.send().await.map_err(network_error)?;
            if response.status().is_success() || response.status() == StatusCode::PARTIAL_CONTENT {
                return Ok(response);
            }
            return Err(map_status(
                response.status(),
                "pCloud stream could not be read",
            ));
        }
        let mut headers = HeaderMap::new();
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );
        if let Some((start, end)) = range {
            headers.insert(header::RANGE, value(&format!("bytes={start}-{end}"))?);
        }
        if let Some(validator) = validator {
            headers.insert(header::IF_RANGE, value(validator)?);
        }
        self.request(Method::GET, url, headers, Body::Empty).await
    }

    fn pcloud_path(&self, url: &Url) -> SourceResult<String> {
        self.resolve_href(&self.root, url.as_str())?;
        let path = url
            .path()
            .strip_prefix(self.root.path())
            .ok_or(SourceError::NotFound)?;
        let decoded = percent_encoding::percent_decode_str(path)
            .decode_utf8()
            .map_err(|_| SourceError::NotFound)?;
        if decoded.split('/').any(|part| matches!(part, "." | "..")) {
            return Err(SourceError::InvalidRequest(
                "pCloud path is outside the configured folder",
            ));
        }
        Ok(if decoded.trim_matches('/').is_empty() {
            "/".into()
        } else {
            format!("/{}", decoded.trim_matches('/'))
        })
    }

    async fn pcloud_request(&self, method: &str, path: &str) -> SourceResult<PCloudResponse> {
        let api = self.pcloud.as_ref().ok_or(SourceError::NotFound)?;
        let endpoint = api
            .base_url
            .join(method)
            .map_err(|error| SourceError::Other(error.to_string()))?;
        let request = self.http.get(endpoint).bearer_auth(&api.token);
        let request = if method == "listfolder" && path == "/" {
            request.query(&[("folderid", "0")])
        } else {
            request.query(&[("path", path)])
        };
        let response = request.send().await.map_err(network_error)?;
        if !response.status().is_success() {
            return Err(map_status(response.status(), "pCloud API request failed"));
        }
        let response: PCloudResponse = response.json().await.map_err(network_error)?;
        if response.result != 0 {
            return Err(match response.result {
                1000 | 2000 | 2003 => SourceError::Auth("pCloud access token was rejected".into()),
                2005 => SourceError::NotFound,
                result => SourceError::Other(
                    response
                        .error
                        .unwrap_or_else(|| format!("pCloud API error {result}")),
                ),
            });
        }
        Ok(response)
    }

    fn pcloud_entry(&self, parent: &Url, metadata: PCloudMetadata) -> SourceResult<dav::Entry> {
        let mut href = parent.clone();
        if !metadata.name.is_empty() {
            href.path_segments_mut()
                .map_err(|_| SourceError::NotFound)?
                .pop_if_empty()
                .push(&metadata.name);
            if metadata.isfolder {
                href.path_segments_mut()
                    .map_err(|_| SourceError::NotFound)?
                    .push("");
            }
        }
        let modified = metadata.modified.as_ref().and_then(|value| {
            let modified =
                if let Some(seconds) = value.as_i64().or_else(|| value.as_str()?.parse().ok()) {
                    time::OffsetDateTime::from_unix_timestamp(seconds).ok()?
                } else {
                    time::OffsetDateTime::parse(
                        value.as_str()?,
                        &time::format_description::well_known::Rfc2822,
                    )
                    .ok()?
                };
            modified
                .format(&time::format_description::well_known::Rfc2822)
                .ok()
        });
        let native_id = metadata
            .fileid
            .or(metadata.folderid)
            .map(|id| format!("pcloud:{}", json_id(id)))
            .filter(|id| !id.ends_with(':'));
        Ok(dav::Entry {
            href: href.into(),
            directory: metadata.isfolder,
            size: metadata.size,
            modified,
            etag: metadata.hash.map(json_id),
            native_id,
            ..dav::Entry::default()
        })
    }

    async fn pcloud_stream_link(&self, path: &str) -> SourceResult<PCloudLink> {
        let api = self.pcloud.as_ref().ok_or(SourceError::NotFound)?;
        let endpoint = api
            .base_url
            .join("getfilelink")
            .map_err(|error| SourceError::Other(error.to_string()))?;
        let response = self
            .http
            .get(endpoint)
            .query(&[("path", path)])
            .bearer_auth(&api.token)
            .send()
            .await
            .map_err(network_error)?;
        if !response.status().is_success() {
            return Err(map_status(
                response.status(),
                "pCloud stream link request failed",
            ));
        }
        let link: PCloudLink = response.json().await.map_err(network_error)?;
        if link.result != 0 {
            return Err(match link.result {
                1000 | 2000 | 2003 => SourceError::Auth("pCloud access token was rejected".into()),
                2009 => SourceError::NotFound,
                _ => SourceError::Other(
                    link.error
                        .unwrap_or_else(|| "pCloud stream link request failed".into()),
                ),
            });
        }
        Ok(link)
    }

    pub async fn upload(&self, url: &Url, file: &Path, create_only: bool) -> SourceResult<()> {
        if self.pcloud.is_some() {
            return Err(SourceError::InvalidRequest("pCloud source is read-only"));
        }
        let mut headers = HeaderMap::new();
        if create_only {
            headers.insert(header::IF_NONE_MATCH, HeaderValue::from_static("*"));
        }
        let response = self
            .request(Method::PUT, url, headers, Body::File(file))
            .await?;
        require_status(
            &response,
            &[StatusCode::CREATED, StatusCode::NO_CONTENT, StatusCode::OK],
        )
    }

    pub async fn move_file(
        &self,
        from: &Url,
        to: &Url,
        overwrite: bool,
        condition: Option<&str>,
    ) -> SourceResult<()> {
        if self.pcloud.is_some() {
            return Err(SourceError::InvalidRequest("pCloud source is read-only"));
        }
        self.resolve_href(&self.root, to.as_str())?;
        let mut headers = HeaderMap::new();
        headers.insert("Destination", value(to.as_str())?);
        headers.insert(
            "Overwrite",
            HeaderValue::from_static(if overwrite { "T" } else { "F" }),
        );
        if let Some(condition) = condition {
            headers.insert("If", value(condition)?);
        }
        let response = self
            .request(
                Method::from_bytes(b"MOVE").unwrap(),
                from,
                headers,
                Body::Empty,
            )
            .await?;
        require_status(&response, &[StatusCode::CREATED, StatusCode::NO_CONTENT])
    }

    /// Creates a collection; one already there is left as it is.
    pub async fn create_collection(&self, url: &Url) -> SourceResult<()> {
        if self.pcloud.is_some() {
            return Err(SourceError::InvalidRequest("pCloud source is read-only"));
        }
        let response = self
            .request(
                Method::from_bytes(b"MKCOL").unwrap(),
                url,
                HeaderMap::new(),
                Body::Empty,
            )
            .await?;
        require_status(
            &response,
            &[StatusCode::CREATED, StatusCode::METHOD_NOT_ALLOWED],
        )
    }

    pub async fn remove(&self, url: &Url) -> SourceResult<()> {
        if self.pcloud.is_some() {
            return Err(SourceError::InvalidRequest("pCloud source is read-only"));
        }
        let response = self
            .request(Method::DELETE, url, HeaderMap::new(), Body::Empty)
            .await?;
        require_status(&response, &[StatusCode::OK, StatusCode::NO_CONTENT])
    }

    pub(crate) async fn request(
        &self,
        method: Method,
        url: &Url,
        headers: HeaderMap,
        body: Body<'_>,
    ) -> SourceResult<Response> {
        self.resolve_href(&self.root, url.as_str())?;
        if self.pcloud.is_some() {
            if !matches!(method, Method::GET | Method::HEAD) || !matches!(body, Body::Empty) {
                return Err(SourceError::InvalidRequest("pCloud source is read-only"));
            }
            let path = self.pcloud_path(url)?;
            let link = self.pcloud_stream_link(&path).await?;
            let host = link
                .hosts
                .iter()
                .find(|host| valid_pcloud_content_host(host))
                .ok_or_else(|| SourceError::Other("pCloud returned no valid stream host".into()))?;
            let target = if link.path.starts_with("https://") {
                Url::parse(&link.path).map_err(|error| SourceError::Other(error.to_string()))?
            } else {
                Url::parse(&format!("https://{host}/"))
                    .and_then(|base| base.join(&link.path))
                    .map_err(|error| SourceError::Other(error.to_string()))?
            };
            if target.scheme() != "https"
                || target.host_str().is_none_or(|host| !valid_pcloud_content_host(host))
                || !target.username().is_empty()
                || target.password().is_some()
            {
                return Err(SourceError::Other("pCloud returned an unsafe stream URL".into()));
            }
            // Forward range conditions, never API credentials, to the content server.
            let mut content_headers = HeaderMap::new();
            content_headers.insert(header::ACCEPT_ENCODING, HeaderValue::from_static("identity"));
            for name in [header::RANGE, header::IF_RANGE] {
                if let Some(value) = headers.get(&name) {
                    content_headers.insert(name, value.clone());
                }
            }
            return self.http.request(method, target).headers(content_headers)
                .send().await.map_err(network_error);
        }
        for attempt in 0..2 {
            let mut request = self
                .http
                .request(method.clone(), url.clone())
                .headers(self.headers.clone())
                .headers(headers.clone());
            match &self.authentication {
                Authentication::Anonymous => {}
                Authentication::Bearer(token) => request = request.bearer_auth(token),
                Authentication::Password { username, password } => {
                    let authorization = {
                        let mut digest = self.digest.lock();
                        digest
                            .as_mut()
                            .map(|prompt| {
                                let uri =
                                    &url[url::Position::BeforePath..url::Position::AfterQuery];
                                let payload = match &body {
                                    Body::Bytes(bytes) => *bytes,
                                    _ => &[],
                                };
                                prompt.respond(&AuthContext::new_with_method(
                                    username.as_str(),
                                    password.as_str(),
                                    uri,
                                    Some(payload),
                                    HttpMethod(method.as_str().into()),
                                ))
                            })
                            .transpose()
                            .map_err(|e| SourceError::Auth(e.to_string()))?
                    };
                    if let Some(mut authorization) = authorization {
                        if authorization.qop == Some(Qop::AUTH_INT)
                            && let Body::File(path) = body
                        {
                            super::digest::file_response(
                                &mut authorization,
                                &method,
                                username,
                                password,
                                path,
                            )
                            .await?;
                        }
                        request = request.header(header::AUTHORIZATION, authorization.to_string());
                    } else {
                        request = request.basic_auth(username, Some(password));
                    }
                }
            }
            request = match &body {
                Body::Empty => request,
                Body::Bytes(bytes) => request.body(bytes.to_vec()),
                Body::File(path) => {
                    let file = tokio::fs::File::open(path).await.map_err(io_error)?;
                    let length = file.metadata().await.map_err(io_error)?.len();
                    request
                        .header(header::CONTENT_LENGTH, length)
                        .body(reqwest::Body::wrap_stream(ReaderStream::new(file)))
                }
            };
            let response = request.send().await.map_err(|error| {
                if error.is_connect() || error.is_timeout() || error.is_body() {
                    self.failed.store(true, Ordering::Relaxed);
                }
                network_error(error)
            })?;
            if matches!(response.status().as_u16(), 502 | 503 | 504) {
                self.failed.store(true, Ordering::Relaxed);
            }
            if response.status() == StatusCode::UNAUTHORIZED
                && attempt == 0
                && matches!(self.authentication, Authentication::Password { .. })
            {
                let challenge = response
                    .headers()
                    .get_all(header::WWW_AUTHENTICATE)
                    .iter()
                    .filter_map(|h| h.to_str().ok())
                    .find_map(|h| digest_auth::parse(h).ok());
                if let Some(challenge) = challenge {
                    *self.digest.lock() = Some(challenge);
                    continue;
                }
            }
            return Ok(response);
        }
        unreachable!()
    }
}

// DAV servers escape names their own way, such as `%28` for `(` or a lowercase `%e8`.
// The root and hrefs re-escape each segment's decoded bytes with url's SPECIAL_PATH_SEGMENT
// set, which `push` gives request URLs, so they match and non-UTF-8 names keep their bytes.
fn canonical_path(url: &mut Url) {
    const SEGMENT: &percent_encoding::AsciiSet = &percent_encoding::CONTROLS
        .add(b' ')
        .add(b'"')
        .add(b'<')
        .add(b'>')
        .add(b'`')
        .add(b'#')
        .add(b'?')
        .add(b'{')
        .add(b'}')
        .add(b'/')
        .add(b'%')
        .add(b'\\');
    let path = url
        .path()
        .split('/')
        .map(|segment| {
            let bytes = std::borrow::Cow::from(percent_encoding::percent_decode_str(segment));
            percent_encoding::percent_encode(&bytes, SEGMENT).to_string()
        })
        .collect::<Vec<_>>()
        .join("/");
    url.set_path(&path);
}

fn xml_headers() -> HeaderMap {
    let mut headers = HeaderMap::new();
    headers.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/xml; charset=utf-8"),
    );
    headers
}

fn require_status(response: &Response, accepted: &[StatusCode]) -> SourceResult<()> {
    if accepted.contains(&response.status()) {
        return Ok(());
    }
    if response.status().is_success()
        && response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|value| value.to_str().ok())
            .is_some_and(|value| value.starts_with("text/html"))
    {
        return Err(SourceError::Auth("The server returned a browser sign-in page instead of WebDAV. Use an app password or the server's WebDAV address.".into()));
    }
    match response.status() {
        StatusCode::UNAUTHORIZED => {
            Err(SourceError::Auth("WebDAV credentials were rejected".into()))
        }
        StatusCode::NOT_FOUND => Err(SourceError::NotFound),
        status => Err(SourceError::Server {
            status: status.as_u16(),
            message: "WebDAV request failed".into(),
        }),
    }
}

fn value(value: &str) -> SourceResult<HeaderValue> {
    HeaderValue::from_str(value).map_err(|e| SourceError::InvalidConfig(e.to_string()))
}

fn network_error(error: reqwest::Error) -> SourceError {
    use std::error::Error;
    let error = error.without_url();
    let mut cause: Option<&(dyn Error + 'static)> = Some(&error);
    while let Some(current) = cause {
        let message = current.to_string();
        let lower = message.to_ascii_lowercase();
        if lower.contains("certificate") || lower.contains("tls") {
            return SourceError::Tls(message);
        }
        cause = current.source();
    }
    SourceError::Network(error.to_string())
}

fn io_error(error: std::io::Error) -> SourceError {
    SourceError::Other(error.to_string())
}
