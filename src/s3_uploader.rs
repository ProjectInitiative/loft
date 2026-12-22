use anyhow::Result;
use aws_config::defaults;
use aws_config::BehaviorVersion;
use aws_sdk_s3::config::{Credentials, Region};
use aws_sdk_s3::primitives::ByteStream;
use aws_sdk_s3::Client;
use aws_smithy_runtime_api::box_error::BoxError;
use aws_smithy_runtime_api::client::interceptors::context::BeforeTransmitInterceptorContextMut;
use aws_smithy_runtime_api::client::interceptors::Intercept;
use aws_smithy_runtime_api::client::runtime_components::RuntimeComponents;
use aws_smithy_types::config_bag::ConfigBag;
use futures::StreamExt;
use http::StatusCode;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use tokio::sync::Semaphore;
use tracing::{debug, info, warn};

use aws_sdk_s3::types::CompletedPart;
use chrono::{DateTime, Utc};
use tokio::fs::File;
use tokio::io::AsyncReadExt;

use crate::cache_checker::RemoteCacheStorage;
use crate::config::S3Config;
use bytes::Bytes;
use futures::future::BoxFuture;

const MIN_MULTIPART_UPLOAD_SIZE: u64 = 8 * 1024 * 1024; // 8 MB

/// A client for uploading files to an S3 bucket.
pub struct S3Uploader {
    client: Client,
    bucket: String,
}

impl S3Uploader {
    /// Creates a new S3 uploader from the given configuration.
    pub async fn new(config: &S3Config) -> Result<Self> {
        let access_key = config
            .access_key
            .clone()
            .or_else(|| std::env::var("AWS_ACCESS_KEY_ID").ok());
        let secret_key = config
            .secret_key
            .clone()
            .or_else(|| std::env::var("AWS_SECRET_ACCESS_KEY").ok());

        let (access_key, secret_key) = match (access_key, secret_key) {
            (Some(ak), Some(sk)) => (ak, sk),
            _ => return Err(anyhow::anyhow!("AWS access key and secret key must be provided either in config or as environment variables (AWS_ACCESS_KEY_ID, AWS_SECRET_ACCESS_KEY)")),
        };

        let config_loader = defaults(BehaviorVersion::latest())
            .endpoint_url(config.endpoint.as_str())
            .region(Region::new(config.region.clone()))
            .credentials_provider(Credentials::new(
                &access_key,
                &secret_key,
                None,
                None,
                "default",
            ))
            .retry_config(aws_config::retry::RetryConfig::standard().with_max_attempts(3));

        let sdk_config = config_loader.load().await;

        let mut s3_config_builder =
            aws_sdk_s3::config::Builder::from(&sdk_config).force_path_style(true);

        let mut extra_headers = config.extra_headers.clone();

        for (env_name, env_value) in std::env::vars() {
            if let Some(header_name) = env_name.strip_prefix("LOFT_EXTRA_HEADER_") {
                let header_name = header_name.replace('_', "-");
                extra_headers.insert(header_name, env_value);
            }
        }

        if !extra_headers.is_empty() {
            s3_config_builder = s3_config_builder.interceptor(CustomHeadersInterceptor {
                headers: extra_headers,
            });
        }

        let s3_config = s3_config_builder.build();
        let client = Client::from_conf(s3_config);

        Ok(S3Uploader {
            client,
            bucket: config.bucket.clone(),
        })
    }

    /// Checks if a list of store paths already exist in the cache.
    pub async fn check_paths_exist(
        &self,
        store_paths: &[String],
        max_concurrency: usize,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let semaphore = Arc::new(Semaphore::new(max_concurrency));

        let mut missing_paths = Vec::new();
        let mut found_paths = Vec::new();

        let results = futures::stream::iter(store_paths.iter().cloned().map(|path_str| {
            let client = self.client.clone();
            let bucket = self.bucket.clone();
            let semaphore = semaphore.clone();

            async move {
                let _permit = semaphore.acquire().await.expect("semaphore closed");

                let hash = match crate::local_cache::LocalCache::extract_hash_from_path(&path_str) {
                    Ok(h) => h,
                    Err(e) => {
                        debug!(
                            "Failed to extract hash from store path '{}': {}",
                            path_str, e
                        );
                        return Err((path_str, e.to_string()));
                    }
                };

                let key = format!("{}.narinfo", hash);
                debug!("Checking S3 for key: {}", key);

                match client.head_object().bucket(&bucket).key(&key).send().await {
                    Ok(_) => {
                        debug!("'{}' already exists in the cache. Skipping.", path_str);
                        Ok::<_, (String, String)>((path_str, true))
                    }
                    Err(e) => {
                        debug!("HeadObject for key '{}' failed: {:?}", key, e);

                        let is_not_found =
                            if let aws_sdk_s3::error::SdkError::ServiceError(service_error) = &e {
                                service_error.raw().status() == StatusCode::NOT_FOUND.into()
                            } else {
                                false
                            };

                        if is_not_found {
                            debug!("'{}' not found in cache. Will upload.", path_str);
                        } else {
                            warn!(
                            "Unexpected error during cache check for path '{}' with key '{}': {:?}",
                            path_str, key, e
                        );
                        }

                        Ok::<_, (String, String)>((path_str, false))
                    }
                }
            }
        }))
        .buffer_unordered(max_concurrency)
        .collect::<Vec<_>>()
        .await;

        for res in results {
            match res {
                Ok((path, true)) => found_paths.push(path),
                Ok((path, false)) | Err((path, _)) => missing_paths.push(path),
            }
        }

        Ok((missing_paths, found_paths))
    }

    /// Lists all .narinfo keys in the S3 bucket.
    pub async fn list_all_narinfo_keys(&self) -> Result<Vec<String>> {
        let mut all_hashes = Vec::new();
        let mut continuation_token: Option<String> = None;

        loop {
            let mut request = self.client.list_objects_v2().bucket(&self.bucket);

            if let Some(token) = continuation_token {
                request = request.continuation_token(token);
            }

            let output = request.send().await?;

            if let Some(contents) = output.contents {
                for object in contents {
                    if let Some(key) = object.key {
                        // Keys in S3 are like "jk4p7c6zr6hlszif7cc8q7hr58p121c0.narinfo"
                        // They do NOT have "sha256:" prefix.
                        if let Some(hash) = key.strip_suffix(".narinfo") {
                            all_hashes.push(hash.to_string());
                        }
                    }
                }
            }

            continuation_token = output.next_continuation_token;

            if continuation_token.is_none() {
                break;
            }
        }

        debug!(
            "Found {} .narinfo hashes in S3 bucket '{}'.",
            all_hashes.len(),
            self.bucket
        );
        Ok(all_hashes)
    }

    /// Uploads a stream of bytes to S3 using multipart upload.
    pub async fn upload_stream<S>(&self, stream: S, key: &str) -> Result<()>
    where
        S: futures::Stream<Item = std::result::Result<Bytes, anyhow::Error>> + Send + 'static,
    {
        info!("Initiating streaming multipart upload for '{}'.", key);

        let multipart_upload_res = self
            .client
            .create_multipart_upload()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await?;

        let upload_id = multipart_upload_res
            .upload_id
            .ok_or_else(|| anyhow::anyhow!("Failed to get upload ID"))?;

        let mut parts: Vec<CompletedPart> = Vec::new();
        let mut part_number = 1;

        let mut pinned_stream = Box::pin(stream);
        let mut current_part_buffer = Vec::new();

        let upload_result: Result<()> = async {
            while let Some(chunk_res) = pinned_stream.next().await {
                let chunk = chunk_res?;
                current_part_buffer.extend_from_slice(&chunk);

                if current_part_buffer.len() >= MIN_MULTIPART_UPLOAD_SIZE as usize {
                    let stream = ByteStream::from(current_part_buffer.clone());

                    let upload_part_res = self
                        .client
                        .upload_part()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&upload_id)
                        .part_number(part_number)
                        .body(stream)
                        .send()
                        .await?;

                    parts.push(
                        CompletedPart::builder()
                            .part_number(part_number)
                            .e_tag(upload_part_res.e_tag.unwrap_or_default())
                            .build(),
                    );

                    part_number += 1;
                    current_part_buffer.clear();
                }
            }

            // Upload the final part if there's anything left
            if !current_part_buffer.is_empty() || part_number == 1 {
                let stream = ByteStream::from(current_part_buffer);

                let upload_part_res = self
                    .client
                    .upload_part()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .part_number(part_number)
                    .body(stream)
                    .send()
                    .await?;

                parts.push(
                    CompletedPart::builder()
                        .part_number(part_number)
                        .e_tag(upload_part_res.e_tag.unwrap_or_default())
                        .build(),
                );
            }

            self.client
                .complete_multipart_upload()
                .bucket(&self.bucket)
                .key(key)
                .upload_id(&upload_id)
                .multipart_upload(
                    aws_sdk_s3::types::CompletedMultipartUpload::builder()
                        .set_parts(Some(parts))
                        .build(),
                )
                .send()
                .await?;
            Ok(())
        }
        .await;

        match upload_result {
            Ok(_) => {
                info!("Successfully uploaded stream to '{}'.", key);
            }
            Err(e) => {
                warn!("Streaming upload failed for '{}'. Aborting...", key);
                let _ = self
                    .client
                    .abort_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .send()
                    .await;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Uploads a file to S3, using multipart upload for large files.
    pub async fn upload_file(&self, file_path: &Path, key: &str) -> Result<()> {
        let file_size = tokio::fs::metadata(file_path).await?.len();

        if file_size < MIN_MULTIPART_UPLOAD_SIZE {
            // Use single PUT for small files
            let stream = ByteStream::from_path(file_path).await?;
            self.client
                .put_object()
                .bucket(&self.bucket)
                .key(key)
                .body(stream)
                .send()
                .await?;
            info!(
                "Successfully uploaded '{}' to '{}' using single PUT.",
                file_path.display(),
                key
            );
        } else {
            // Use multipart upload for large files
            info!(
                "Initiating multipart upload for '{}' ({} bytes).",
                file_path.display(),
                file_size
            );

            let multipart_upload_res = self
                .client
                .create_multipart_upload()
                .bucket(&self.bucket)
                .key(key)
                .send()
                .await?;

            let upload_id = multipart_upload_res
                .upload_id
                .ok_or_else(|| anyhow::anyhow!("Failed to get upload ID"))?;

            let mut parts: Vec<CompletedPart> = Vec::new();
            let mut file = match File::open(file_path).await {
                Ok(f) => f,
                Err(e) => {
                    self.client
                        .abort_multipart_upload()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&upload_id)
                        .send()
                        .await?;
                    return Err(e.into());
                }
            };
            let mut part_number = 1;
            let mut bytes_read = 0;

            let upload_result: Result<()> = async {
                while bytes_read < file_size {
                    let mut buffer = vec![0; MIN_MULTIPART_UPLOAD_SIZE as usize];
                    let read_len = file.read(&mut buffer).await?;

                    if read_len == 0 {
                        break; // End of file
                    }

                    let chunk = &buffer[..read_len];
                    let stream = ByteStream::from(chunk.to_vec());

                    let upload_part_res = self
                        .client
                        .upload_part()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&upload_id)
                        .part_number(part_number)
                        .body(stream)
                        .send()
                        .await?;

                    parts.push(
                        CompletedPart::builder()
                            .part_number(part_number)
                            .e_tag(upload_part_res.e_tag.unwrap_or_default())
                            .build(),
                    );

                    bytes_read += read_len as u64;
                    part_number += 1;
                }

                self.client
                    .complete_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .multipart_upload(
                        aws_sdk_s3::types::CompletedMultipartUpload::builder()
                            .set_parts(Some(parts))
                            .build(),
                    )
                    .send()
                    .await?;
                Ok(())
            }
            .await;

            match upload_result {
                Ok(_) => {
                    info!(
                        "Successfully uploaded '{}' to '{}' using multipart upload.",
                        file_path.display(),
                        key
                    );
                }
                Err(e) => {
                    warn!(
                        "Multipart upload failed for '{}'. Aborting...",
                        file_path.display()
                    );
                    let _ = self
                        .client
                        .abort_multipart_upload()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&upload_id)
                        .send()
                        .await;
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Uploads bytes to the S3 bucket, using multipart upload for large byte arrays.
    pub async fn upload_bytes(&self, bytes: Vec<u8>, key: &str) -> Result<()> {
        let bytes_len = bytes.len() as u64;

        if bytes_len < MIN_MULTIPART_UPLOAD_SIZE {
            // Use single PUT for small byte arrays
            let stream = ByteStream::from(bytes);
            self.client
                .put_object()
                .bucket(&self.bucket)
                .key(key)
                .body(stream)
                .send()
                .await?;
            info!("Successfully uploaded bytes to '{}' using single PUT.", key);
        } else {
            // Use multipart upload for large byte arrays
            info!(
                "Initiating multipart upload for bytes ({} bytes).",
                bytes_len
            );

            let multipart_upload_res = self
                .client
                .create_multipart_upload()
                .bucket(&self.bucket)
                .key(key)
                .send()
                .await?;

            let upload_id = multipart_upload_res
                .upload_id
                .ok_or_else(|| anyhow::anyhow!("Failed to get upload ID"))?;

            let mut parts: Vec<CompletedPart> = Vec::new();
            let mut current_pos = 0;
            let mut part_number = 1;

            let upload_result: Result<()> = async {
                while current_pos < bytes_len {
                    let end_pos = (current_pos + MIN_MULTIPART_UPLOAD_SIZE).min(bytes_len);
                    let chunk = &bytes[current_pos as usize..end_pos as usize];
                    let stream = ByteStream::from(chunk.to_vec());

                    let upload_part_res = self
                        .client
                        .upload_part()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&upload_id)
                        .part_number(part_number)
                        .body(stream)
                        .send()
                        .await?;

                    parts.push(
                        CompletedPart::builder()
                            .part_number(part_number)
                            .e_tag(upload_part_res.e_tag.unwrap_or_default())
                            .build(),
                    );

                    current_pos = end_pos;
                    part_number += 1;
                }

                self.client
                    .complete_multipart_upload()
                    .bucket(&self.bucket)
                    .key(key)
                    .upload_id(&upload_id)
                    .multipart_upload(
                        aws_sdk_s3::types::CompletedMultipartUpload::builder()
                            .set_parts(Some(parts))
                            .build(),
                    )
                    .send()
                    .await?;
                Ok(())
            }
            .await;

            match upload_result {
                Ok(_) => {
                    info!(
                        "Successfully uploaded bytes to '{}' using multipart upload.",
                        key
                    );
                }
                Err(e) => {
                    warn!(
                        "Multipart upload failed for bytes to '{}'. Aborting...",
                        key
                    );
                    let _ = self
                        .client
                        .abort_multipart_upload()
                        .bucket(&self.bucket)
                        .key(key)
                        .upload_id(&upload_id)
                        .send()
                        .await;
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// Uploads the nix-cache-info file to the root of the bucket.
    pub async fn upload_nix_cache_info(&self, config: &crate::config::Config) -> Result<()> {
        let compression_str = match config.loft.compression {
            crate::config::Compression::Xz => "xz",
            crate::config::Compression::Zstd => "zstd",
        };
        let content = format!(
            "StoreDir: /nix/store\nWantMassQuery: 1\nPriority: 30\nCompression: {}\n",
            compression_str
        );
        let key = "nix-cache-info";
        self.upload_bytes(content.into_bytes(), key).await?;
        info!("Successfully uploaded 'nix-cache-info' to '{}'.", key);
        Ok(())
    }

    /// Lists objects in the S3 bucket.
    pub async fn list_objects(
        &self,
        continuation_token: Option<String>,
    ) -> Result<aws_sdk_s3::operation::list_objects_v2::ListObjectsV2Output> {
        let mut request = self.client.list_objects_v2().bucket(&self.bucket);

        if let Some(token) = continuation_token {
            request = request.continuation_token(token);
        }

        let output = request.send().await?;
        Ok(output)
    }

    /// Deletes an object from the S3 bucket.
    pub async fn delete_object(&self, key: &str) -> Result<()> {
        self.client
            .delete_object()
            .bucket(&self.bucket)
            .key(key)
            .send()
            .await?;
        debug!("Successfully deleted object: {}", key);
        Ok(())
    }

    /// Gets the total size of all objects in the S3 bucket in bytes.
    /// This can be an expensive operation for large buckets.
    pub async fn get_bucket_size(&self) -> Result<u64> {
        info!("Calculating current bucket size...");
        let mut total_size: u64 = 0;
        let mut continuation_token: Option<String> = None;

        loop {
            let output = self.list_objects(continuation_token.clone()).await?;

            if let Some(contents) = output.contents {
                for object in contents {
                    if let Some(size) = object.size {
                        total_size += size as u64;
                    }
                }
            }

            continuation_token = output.next_continuation_token;

            if continuation_token.is_none() {
                break;
            }
        }
        info!("Current bucket size: {} bytes", total_size);
        Ok(total_size)
    }
}

impl RemoteCacheStorage for S3Uploader {
    fn check_paths_exist<'a>(
        &'a self,
        store_paths: &'a [String],
        max_concurrency: usize,
    ) -> BoxFuture<'a, Result<(Vec<String>, Vec<String>)>> {
        Box::pin(async move { self.check_paths_exist(store_paths, max_concurrency).await })
    }

    fn list_all_hashes<'a>(&'a self) -> BoxFuture<'a, Result<Vec<String>>> {
        Box::pin(async move { self.list_all_narinfo_keys().await })
    }
}

#[derive(Debug)]
struct CustomHeadersInterceptor {
    headers: HashMap<String, String>,
}

impl Intercept for CustomHeadersInterceptor {
    fn name(&self) -> &'static str {
        "custom_headers_interceptor"
    }

    fn modify_before_transmit(
        &self,
        context: &mut BeforeTransmitInterceptorContextMut<'_>,
        _runtime_components: &RuntimeComponents,
        _cfg: &mut ConfigBag,
    ) -> Result<(), BoxError> {
        let headers = context.request_mut().headers_mut();
        for (name, value) in &self.headers {
            headers.insert(
                http::HeaderName::from_bytes(name.as_bytes())?,
                http::HeaderValue::from_str(value)?,
            );
        }
        Ok(())
    }
}

// Helper trait to convert aws_sdk_s3::types::DateTime to chrono::DateTime<Utc>
pub trait AwsDateTimeExt {
    fn to_chrono_utc(&self) -> DateTime<Utc>;
}

impl AwsDateTimeExt for aws_sdk_s3::primitives::DateTime {
    fn to_chrono_utc(&self) -> DateTime<Utc> {
        let secs = self.secs();
        let nanos = self.as_nanos();

        DateTime::<Utc>::from_timestamp(secs, nanos as u32).unwrap_or_else(|| {
            warn!("Invalid timestamp from S3, falling back to Utc::now()");
            Utc::now()
        })
    }
}
