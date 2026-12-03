use crate::api::binary_upload::describe_request_error;
use crate::api::Command;
use crate::utils::prn_parser::Prn;
use crate::utils::{PRNType, PRNValueParser};
use crate::{ApiSnafu, Error, GlobalOptions};
use clap::Parser;
use peridio_sdk::api::artifact_versions::GetArtifactVersionParams;
use peridio_sdk::api::artifacts::GetArtifactParams;
use peridio_sdk::api::binaries::{GetBinaryDownloadUrlParams, GetBinaryParams};

use peridio_sdk::api::bundles::{Bundle, GetBundleParams};
use peridio_sdk::api::Api;
use serde_json::Map;
use snafu::ResultExt;
use std::io;
use std::path::PathBuf;

// Import shared bundle format structs
use super::{
    ArtifactInfo, ArtifactVersionInfo, BinaryInfo, BundleInfo, BundleJson, ManifestItem,
    SignatureInfo,
};

use std::collections::HashMap;

#[derive(Parser, Debug)]
pub struct PullCommand {
    /// The PRN of the bundle to pull.
    #[arg(
        long,
        value_parser = PRNValueParser::new(PRNType::Bundle)
    )]
    bundle_prn: String,

    /// Output file path for the bundle archive. If not specified, uses bundle name or ID.
    #[arg(short, long)]
    output: Option<PathBuf>,
}

const CONNECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// The HTTP client for binary downloads. Download URLs are served through a CDN whose firewall
/// rejects requests that carry no `User-Agent`, so every request identifies itself. No `Referer`
/// is sent on a redirect, because the signed query string would end up in it.
fn download_client() -> Result<reqwest::Client, Error> {
    reqwest::Client::builder()
        .user_agent(concat!("peridio-cli/", env!("CARGO_PKG_VERSION")))
        .referer(false)
        .connect_timeout(CONNECT_TIMEOUT)
        .build()
        .map_err(|e| Error::Generic {
            error: format!("Failed to create HTTP client: {e}"),
        })
}

/// Downloads a binary and checks its size against the manifest. A non-success response is
/// reported with its status instead of being taken for the content. Download URLs are signed, so
/// they are kept out of error messages.
async fn download_binary(
    client: &reqwest::Client,
    url: &str,
    binary_id: &str,
    expected_size: u64,
) -> Result<Vec<u8>, Error> {
    let response = client.get(url).send().await.map_err(|e| Error::Generic {
        error: format!(
            "Failed to download binary {binary_id}: {}",
            describe_request_error(e, url)
        ),
    })?;

    let status = response.status();
    if !status.is_success() {
        return Err(Error::Generic {
            error: format!("Failed to download binary {binary_id}: HTTP {status}"),
        });
    }

    let content = response
        .bytes()
        .await
        .map_err(|e| Error::Generic {
            error: format!(
                "Failed to read content of binary {binary_id}: {}",
                describe_request_error(e, url)
            ),
        })?
        .to_vec();

    let actual_size = content.len() as u64;
    if actual_size != expected_size {
        return Err(Error::Generic {
            error: format!(
                "Size mismatch for binary {binary_id}: expected {expected_size}, got {actual_size}"
            ),
        });
    }

    Ok(content)
}

/// Extract the resource ID from a PRN
fn extract_id_from_prn(prn: &str) -> Result<String, Error> {
    let parsed = Prn::parse(prn).map_err(|e| Error::Generic {
        error: format!("Failed to parse PRN {}: {}", prn, e),
    })?;
    Ok(parsed.resource_id)
}

impl Command<PullCommand> {
    pub async fn run(self, global_options: GlobalOptions) -> Result<(), Error> {
        // Ensure we use API version 2 for bundle calls since we need the bundle hash field.
        // API v1 bundles don't include bundle hash information which is required
        // for proper bundle manifest generation and content verification.
        let mut global_options = global_options;
        global_options.api_version = Some(2);
        let api = Api::from(global_options);

        // Fetch bundle details
        let bundle_response = api
            .bundles()
            .get(GetBundleParams {
                prn: self.inner.bundle_prn.clone(),
            })
            .await
            .context(ApiSnafu)?
            .ok_or_else(|| Error::Generic {
                error: "Bundle not found".to_string(),
            })?;

        let output_path = self.inner.determine_output_path(&bundle_response.bundle)?;

        // Build the bundle.json structure
        let bundle_json = self
            .inner
            .build_bundle_json(&api, &bundle_response.bundle)
            .await?;

        // Create the CPIO archive
        self.inner
            .create_bundle_archive(&api, &bundle_json, &output_path)
            .await?;

        eprintln!("Bundle pulled successfully to: {}", output_path.display());
        Ok(())
    }
}

impl PullCommand {
    fn determine_output_path(&self, bundle: &Bundle) -> Result<PathBuf, Error> {
        if let Some(output) = &self.output {
            return Ok(output.clone());
        }

        // Generate filename from bundle name or PRN
        let filename = match bundle {
            Bundle::V1(bundle_v1) => bundle_v1.name.as_deref().unwrap_or(&bundle_v1.prn),
            Bundle::V2(bundle_v2) => bundle_v2.name.as_deref().unwrap_or(&bundle_v2.prn),
        };

        // Sanitize filename and add extension
        let safe_filename = filename
            .chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '-' || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>();

        Ok(PathBuf::from(format!("{}.cpio.zst", safe_filename)))
    }

    async fn build_bundle_json(&self, api: &Api, bundle: &Bundle) -> Result<BundleJson, Error> {
        // Only support V2 bundles for pull command
        let bundle_v2 = match bundle {
            Bundle::V1(_) => {
                return Err(Error::Generic {
                    error: "Bundle pull only supports V2 bundles".to_string(),
                });
            }
            Bundle::V2(bundle_v2) => bundle_v2,
        };

        let mut artifacts: HashMap<String, ArtifactInfo> = HashMap::new();
        let mut manifest: Vec<ManifestItem> = Vec::new();
        let mut binary_prn_map: HashMap<String, String> = HashMap::new(); // binary_id -> binary_prn

        // Process each binary in the bundle to build the manifest and artifacts structure
        for bundle_binary in &bundle_v2.binaries {
            // Fetch binary details
            let binary_response = api
                .binaries()
                .get(GetBinaryParams {
                    prn: bundle_binary.prn.clone(),
                })
                .await
                .context(ApiSnafu)?
                .ok_or_else(|| Error::Generic {
                    error: format!("Binary {} not found", bundle_binary.prn),
                })?;

            let binary = &binary_response.binary;

            // Fetch artifact version details
            let artifact_version_response = api
                .artifact_versions()
                .get(GetArtifactVersionParams {
                    prn: binary.artifact_version_prn.clone(),
                })
                .await
                .context(ApiSnafu)?
                .ok_or_else(|| Error::Generic {
                    error: format!("Artifact version {} not found", binary.artifact_version_prn),
                })?;

            let artifact_version = &artifact_version_response.artifact_version;

            // Fetch artifact details
            let artifact_response = api
                .artifacts()
                .get(GetArtifactParams {
                    prn: artifact_version.artifact_prn.clone(),
                })
                .await
                .context(ApiSnafu)?
                .ok_or_else(|| Error::Generic {
                    error: format!("Artifact {} not found", artifact_version.artifact_prn),
                })?;

            let artifact = &artifact_response.artifact;

            // Convert binary signatures to our format
            let signatures = if let Some(binary_signatures) = &binary.signatures {
                binary_signatures
                    .iter()
                    .map(|sig| SignatureInfo {
                        keyid: sig.keyid.clone(),
                        sig: sig.signature.clone(),
                    })
                    .collect()
            } else {
                Vec::new()
            };

            // Build the binary info
            let binary_info = BinaryInfo {
                description: binary.description.clone(),
                signatures,
            };

            // Create manifest item
            let binary_id = extract_id_from_prn(&binary.prn)?;
            let manifest_item = ManifestItem {
                hash: binary.hash.clone().unwrap_or_default(),
                size: binary.size.unwrap_or(0),
                binary_id: binary_id.clone(),
                target: binary.target.clone(),
                artifact_version_id: extract_id_from_prn(&artifact_version.prn)?,
                artifact_id: extract_id_from_prn(&artifact.prn)?,
                custom_metadata: bundle_binary
                    .custom_metadata
                    .clone()
                    .unwrap_or_else(Map::new),
            };

            // Store the PRN mapping for later use in downloads
            binary_prn_map.insert(binary_id, binary.prn.clone());
            manifest.push(manifest_item);

            // Add to artifacts structure
            let artifact_info = artifacts
                .entry(extract_id_from_prn(&artifact.prn)?)
                .or_insert_with(|| ArtifactInfo {
                    name: artifact.name.clone(),
                    description: artifact.description.clone(),
                    versions: HashMap::new(),
                });

            let version_info = artifact_info
                .versions
                .entry(extract_id_from_prn(&artifact_version.prn)?)
                .or_insert_with(|| ArtifactVersionInfo {
                    version: artifact_version.version.clone(),
                    description: artifact_version.description.clone(),
                    binaries: HashMap::new(),
                });

            version_info
                .binaries
                .insert(extract_id_from_prn(&binary.prn)?, binary_info);
        }

        // Bundle signatures need to be fetched separately using bundle_signatures API
        // TODO: Implement bundle signatures fetching using ListBundleSignaturesParams
        // when the correct API method is available (not .list() on bundle_signatures())
        let bundle_sigs = Vec::new();

        // Build the bundle info
        let bundle_info = BundleInfo {
            id: extract_id_from_prn(&bundle_v2.prn)?,
            name: bundle_v2.name.clone(),
            hash: bundle_v2.hash.clone(),
            signatures: bundle_sigs,
            manifest,
        };

        let result = BundleJson {
            artifacts,
            bundle: bundle_info,
        };

        // Debug: Print the bundle.json structure
        eprintln!("DEBUG: Generated bundle.json:");
        eprintln!(
            "{}",
            serde_json::to_string_pretty(&result)
                .unwrap_or_else(|e| format!("Failed to serialize bundle.json: {}", e))
        );

        Ok(result)
    }

    async fn create_bundle_archive(
        &self,
        api: &Api,
        bundle_json: &BundleJson,
        output_path: &PathBuf,
    ) -> Result<(), Error> {
        // First, we need to rebuild the PRN mapping by re-fetching bundle details
        // This is necessary because we only store IDs in the bundle format
        let bundle_response = api
            .bundles()
            .get(GetBundleParams {
                prn: self.bundle_prn.clone(),
            })
            .await
            .context(ApiSnafu)?
            .ok_or_else(|| Error::Generic {
                error: "Bundle not found during archive creation".to_string(),
            })?;

        let bundle_v2 = match &bundle_response.bundle {
            Bundle::V2(bundle_v2) => bundle_v2,
            _ => {
                return Err(Error::Generic {
                    error: "Expected V2 bundle".to_string(),
                });
            }
        };

        // Build binary_id to PRN mapping
        let mut binary_prn_map: HashMap<String, String> = HashMap::new();
        for bundle_binary in &bundle_v2.binaries {
            let binary_response = api
                .binaries()
                .get(GetBinaryParams {
                    prn: bundle_binary.prn.clone(),
                })
                .await
                .context(ApiSnafu)?
                .ok_or_else(|| Error::Generic {
                    error: format!("Binary {} not found", bundle_binary.prn),
                })?;

            let binary_id = extract_id_from_prn(&binary_response.binary.prn)?;
            binary_prn_map.insert(binary_id, binary_response.binary.prn.clone());
        }
        // Create output file and zstd encoder directly
        let output_file = std::fs::File::create(output_path).map_err(|e| Error::Generic {
            error: format!(
                "Failed to create output file {}: {}",
                output_path.display(),
                e
            ),
        })?;

        let mut zstd_writer = zstd::Encoder::new(output_file, 3).map_err(|e| Error::Generic {
            error: format!("Failed to create zstd encoder: {}", e),
        })?;

        // Serialize bundle.json
        let bundle_json_content =
            serde_json::to_vec_pretty(bundle_json).map_err(|e| Error::Generic {
                error: format!("Failed to serialize bundle.json: {}", e),
            })?;

        // Write bundle.json as first entry using CPIO format
        let bundle_json_builder = cpio::NewcBuilder::new("bundle.json");
        let bundle_json_size = bundle_json_content.len() as u32;
        let mut bundle_json_writer = bundle_json_builder.write(zstd_writer, bundle_json_size);
        io::copy(&mut bundle_json_content.as_slice(), &mut bundle_json_writer).map_err(|e| {
            Error::Generic {
                error: format!("Failed to write bundle.json content: {}", e),
            }
        })?;
        zstd_writer = bundle_json_writer.finish().map_err(|e| Error::Generic {
            error: format!("Failed to finish bundle.json entry: {}", e),
        })?;

        eprintln!("Added bundle.json to archive");

        let download_client = download_client()?;

        // Download and add each binary in manifest order
        for (index, manifest_item) in bundle_json.bundle.manifest.iter().enumerate() {
            eprintln!(
                "Downloading binary {}/{}: {}",
                index + 1,
                bundle_json.bundle.manifest.len(),
                manifest_item.target
            );

            // Get the PRN for this binary_id
            let binary_prn = binary_prn_map
                .get(&manifest_item.binary_id)
                .ok_or_else(|| Error::Generic {
                    error: format!("PRN not found for binary_id: {}", manifest_item.binary_id),
                })?;

            // Get the download URL for the binary
            let download_url_response = api
                .binaries()
                .download_url(GetBinaryDownloadUrlParams {
                    prn: binary_prn.clone(),
                })
                .await
                .context(ApiSnafu)?
                .ok_or_else(|| Error::Generic {
                    error: format!(
                        "Download URL not found for binary {}",
                        manifest_item.binary_id
                    ),
                })?;

            // Download the actual binary content
            let binary_content = download_binary(
                &download_client,
                &download_url_response.download_url,
                &manifest_item.binary_id,
                manifest_item.size,
            )
            .await?;

            // Verify the content hash matches expected hash
            use sha2::{Digest, Sha256};
            let mut hasher = Sha256::new();
            hasher.update(&binary_content);
            let computed_hash = format!("{:x}", hasher.finalize());

            if computed_hash != manifest_item.hash {
                return Err(Error::Generic {
                    error: format!(
                        "Hash mismatch for binary {}: expected {}, got {}",
                        manifest_item.binary_id, manifest_item.hash, computed_hash
                    ),
                });
            }

            // Get artifact name for the binary filename
            let artifact_name = bundle_json
                .artifacts
                .get(&manifest_item.artifact_id)
                .map(|artifact| artifact.name.as_str())
                .unwrap_or(&manifest_item.target);

            // Create CPIO entry for this binary using the artifact name
            let binary_builder = cpio::NewcBuilder::new(artifact_name);
            let binary_size = binary_content.len() as u32;
            let mut binary_writer = binary_builder.write(zstd_writer, binary_size);
            io::copy(&mut binary_content.as_slice(), &mut binary_writer).map_err(|e| {
                Error::Generic {
                    error: format!(
                        "Failed to write binary content for {}: {}",
                        manifest_item.target, e
                    ),
                }
            })?;
            zstd_writer = binary_writer.finish().map_err(|e| Error::Generic {
                error: format!(
                    "Failed to finish binary entry for {}: {}",
                    manifest_item.target, e
                ),
            })?;

            eprintln!(
                "Added {} to archive ({} bytes)",
                artifact_name,
                binary_content.len()
            );
        }

        // Write CPIO trailer
        cpio::newc::trailer(&mut zstd_writer).map_err(|e| Error::Generic {
            error: format!("Failed to write CPIO trailer: {}", e),
        })?;

        // Finish the zstd stream
        zstd_writer.finish().map_err(|e| Error::Generic {
            error: format!("Failed to finish zstd compression: {}", e),
        })?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    /// Serves one response and returns the URL, with a signed-looking query string, and a handle
    /// that yields the request it received (lowercased). With `require_user_agent` the server
    /// behaves like a firewall: a request without a `User-Agent` gets a 403 error page instead.
    async fn mock_cdn(
        require_user_agent: bool,
        status: u16,
        body: &'static str,
    ) -> (String, tokio::task::JoinHandle<String>) {
        mock_cdn_with(require_user_agent, status, body, None, None).await
    }

    /// Like `mock_cdn`, with an optional `Location` header and an optional content length to
    /// declare instead of the body's own, so the body can be cut short.
    async fn mock_cdn_with(
        require_user_agent: bool,
        status: u16,
        body: &'static str,
        location: Option<String>,
        declared_length: Option<usize>,
    ) -> (String, tokio::task::JoinHandle<String>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/binary?Signature=secret",
            listener.local_addr().unwrap()
        );

        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0u8; 1024];

            while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                let n = socket.read(&mut chunk).await.unwrap();
                if n == 0 {
                    break;
                }
                request.extend_from_slice(&chunk[..n]);
            }

            let request = String::from_utf8_lossy(&request).to_lowercase();
            let (status, body) = if require_user_agent && !request.contains("\r\nuser-agent:") {
                (403, "<html><h1>403 ERROR</h1>Request blocked.</html>")
            } else {
                (status, body)
            };

            let location = location
                .map(|l| format!("location: {l}\r\n"))
                .unwrap_or_default();
            let response = format!(
                "HTTP/1.1 {status} X\r\n{location}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                declared_length.unwrap_or(body.len())
            );
            socket.write_all(response.as_bytes()).await.unwrap();

            request
        });

        (url, server)
    }

    #[tokio::test]
    async fn download_sends_a_user_agent_and_returns_the_content() {
        let (url, server) = mock_cdn(true, 200, "hello").await;

        let content = download_binary(&download_client().unwrap(), &url, "bin-1", 5)
            .await
            .unwrap();
        assert_eq!(content, b"hello");

        let request = server.await.unwrap();
        let expected = format!("user-agent: peridio-cli/{}", env!("CARGO_PKG_VERSION"));
        assert!(request.contains(&expected), "{request}");
    }

    #[tokio::test]
    async fn a_firewall_rejection_is_reported_with_its_status() {
        // a client with no User-Agent gets the firewall's error page
        let (url, _server) = mock_cdn(true, 200, "hello").await;

        let err = download_binary(&reqwest::Client::new(), &url, "bin-2", 5)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("bin-2"), "{err}");
        assert!(err.contains("HTTP 403"), "{err}");
        assert!(!err.contains("Size mismatch"), "{err}");
    }

    #[tokio::test]
    async fn an_error_status_is_never_taken_for_the_content() {
        // the error page happens to have the expected size
        let (url, _server) = mock_cdn(false, 404, "12345").await;

        let err = download_binary(&download_client().unwrap(), &url, "bin-3", 5)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("HTTP 404"), "{err}");
    }

    #[tokio::test]
    async fn content_of_the_wrong_size_is_a_size_mismatch() {
        let (url, _server) = mock_cdn(false, 200, "hello").await;

        let err = download_binary(&download_client().unwrap(), &url, "bin-4", 6)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("Size mismatch for binary bin-4: expected 6, got 5"),
            "{err}"
        );
    }

    #[tokio::test]
    async fn errors_do_not_contain_the_signed_url() {
        // a port that was just free and has no listener
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/binary?Signature=secret",
            listener.local_addr().unwrap()
        );
        drop(listener);

        let err = download_binary(&download_client().unwrap(), &url, "bin-5", 5)
            .await
            .unwrap_err()
            .to_string();

        assert!(err.contains("bin-5"), "{err}");
        assert!(err.to_lowercase().contains("refused"), "{err}");
        assert!(!err.contains("secret"), "{err}");
        assert!(!err.contains("127.0.0.1"), "{err}");
    }

    #[tokio::test]
    async fn a_body_cut_short_is_reported_without_the_signed_url() {
        // the response declares 10 bytes and sends 3
        let (url, _server) = mock_cdn_with(false, 200, "abc", None, Some(10)).await;

        let err = download_binary(&download_client().unwrap(), &url, "bin-6", 10)
            .await
            .unwrap_err()
            .to_string();

        assert!(
            err.contains("Failed to read content of binary bin-6"),
            "{err}"
        );
        assert!(!err.contains("secret"), "{err}");
        assert!(!err.contains("127.0.0.1"), "{err}");
    }

    #[tokio::test]
    async fn a_redirect_is_followed_without_sending_the_signed_url_in_a_referer() {
        let (target_url, target) = mock_cdn(false, 200, "hello").await;
        let (url, _server) = mock_cdn_with(false, 302, "", Some(target_url), None).await;

        let content = download_binary(&download_client().unwrap(), &url, "bin-7", 5)
            .await
            .unwrap();
        assert_eq!(content, b"hello");

        let request = target.await.unwrap();
        assert!(!request.contains("referer:"), "{request}");
        assert!(request.contains("user-agent: peridio-cli/"), "{request}");
    }
}
