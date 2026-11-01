use access_controller::Action;
use blob_system::{BytesFrameAllocator, PartId};
use bytes::Bytes;
use futures_util::{StreamExt, io::AsyncWriteExt};
use s3_multipart_registry::{MultipartUploadId, PartReference, traits::S3MultipartRegistry as _};
use s3s::{
    S3Error, S3Request, S3Response, S3Result,
    checksum::ChecksumHasher,
    dto::{ChecksumType, ETag, StreamingBlob, UploadPartInput, UploadPartOutput},
};

use crate::{
    S3Adapter,
    access::S3Access,
    error,
    metadata::{self, MultipartChecksum},
    to_key,
};

use super::put_object::{body_error, check_length};
use crate::checksum::{
    checksum_bytes, checksum_field, enable_checksum, prepare_checksums, verify_checksums,
};

const MAX_PART_SIZE: u64 = 5_368_709_120;

pub(crate) async fn upload_part_access(
    access: &S3Access,
    req: &mut S3Request<UploadPartInput>,
) -> S3Result<()> {
    access
        .authorize(req.credentials.as_ref(), &to_key!(req.input), Action::Write)
        .await
}

pub(crate) async fn upload_part(
    adapter: &S3Adapter,
    mut req: S3Request<UploadPartInput>,
    #[cfg(feature = "metrics")] mut metrics: Option<crate::metrics::RequestMetrics>,
) -> S3Result<S3Response<UploadPartOutput>> {
    let (part_id, expected_length) = validate_input(&req.input)?;
    let upload_id = req
        .input
        .upload_id
        .parse::<MultipartUploadId>()
        .map_err(|_| s3s::s3_error!(NoSuchUpload))?;
    let upload = adapter
        .multipart
        .get(&upload_id)
        .await
        .map_err(error::multipart_registry_error)?
        .ok_or_else(|| s3s::s3_error!(NoSuchUpload))?;

    if upload.bucket != req.input.bucket || upload.key != req.input.key {
        return Err(s3s::s3_error!(NoSuchUpload));
    }

    let configuration = metadata::multipart_checksum(&upload.metadata)?;
    let (mut hasher, trailer_names) = prepare_part_checksums(&req, configuration.as_ref())?;
    let mut body = req
        .input
        .body
        .take()
        .unwrap_or_else(|| StreamingBlob::from_bytes(Bytes::new()));

    let mut scheduler = adapter.config.scheduler;
    let frame_size =
        usize::try_from(adapter.config.writer.frame_size).map_err(S3Error::internal_error)?;
    let mut allocator = BytesFrameAllocator::new(frame_size).map_err(S3Error::internal_error)?;
    let mut writer = adapter
        .blobs
        .write_part(
            upload.blob_id,
            part_id,
            adapter.config.writer,
            &mut allocator,
            &adapter.budget,
            &mut scheduler,
        )
        .await
        .map_err(S3Error::internal_error)?;

    loop {
        let next = tokio::select! {
            biased;
            result = writer.progress() => {
                result.map_err(S3Error::internal_error)?;
                return Err(s3s::s3_error!(InternalError, "writer progress completed unexpectedly"));
            }
            next = body.next() => next,
        };
        let Some(data) = next.transpose().map_err(body_error)? else {
            break;
        };
        #[cfg(feature = "metrics")]
        if let Some(metrics) = metrics.as_mut() {
            metrics
                .add_uploaded_bytes(data.len())
                .map_err(S3Error::internal_error)?;
        }
        check_chunk(writer.length(), data.len(), expected_length)?;
        if !data.is_empty() {
            writer
                .write_all(&data)
                .await
                .map_err(S3Error::internal_error)?;
            hasher.update(&data);
        }
    }

    // Consume EOF and verify signatures, length and checksums before replacing
    // the registered part. A failed body leaves the previous reference intact.
    check_length(writer.length(), expected_length)?;
    let checksum = verify_checksums(
        &req,
        hasher,
        &trailer_names,
        requested_checksums(&req.input),
        req.input.content_md5.as_deref(),
    )?;
    let stored_checksum = configuration
        .as_ref()
        .map(|configuration| checksum_bytes(&checksum, &configuration.algorithm))
        .transpose()?;
    let stream_id = writer.close().await.map_err(S3Error::internal_error)?;

    // Closing already replaced the blob reference. A failed checksum save must
    // not roll back a reference that another upload may have replaced again.
    if let Some(checksum) = stored_checksum {
        adapter
            .multipart
            .save_part_checksum(
                &upload_id,
                PartReference {
                    part_number: u16::try_from(req.input.part_number)
                        .map_err(S3Error::internal_error)?,
                    stream_id,
                },
                checksum,
            )
            .await
            .map_err(error::multipart_registry_error)?;
    }

    success!(metrics);

    Ok(S3Response::new(UploadPartOutput {
        e_tag: Some(ETag::Strong(stream_id.to_string())),
        checksum_crc32: checksum.checksum_crc32,
        checksum_crc32c: checksum.checksum_crc32c,
        checksum_crc64nvme: checksum.checksum_crc64nvme,
        checksum_md5: checksum.checksum_md5,
        checksum_sha1: checksum.checksum_sha1,
        checksum_sha256: checksum.checksum_sha256,
        checksum_sha512: checksum.checksum_sha512,
        checksum_xxhash64: checksum.checksum_xxhash64,
        checksum_xxhash3: checksum.checksum_xxhash3,
        checksum_xxhash128: checksum.checksum_xxhash128,
        ..Default::default()
    }))
}

fn prepare_part_checksums(
    req: &S3Request<UploadPartInput>,
    configuration: Option<&MultipartChecksum>,
) -> S3Result<(ChecksumHasher, Vec<&'static str>)> {
    let expected = requested_checksums(&req.input);
    let has_individual_checksum = expected.iter().any(Option::is_some);
    // Explicit checksum values take precedence over the SDK algorithm selector.
    // Preserve the existing behavior for sessions without configuration.
    let request_algorithm = req
        .input
        .checksum_algorithm
        .as_ref()
        .map(|value| value.as_str());
    let algorithm = if configuration.is_some() && has_individual_checksum {
        None
    } else {
        request_algorithm
    };
    let (mut hasher, trailers) =
        prepare_checksums(req, algorithm, expected, req.input.content_md5.as_deref())?;
    if let Some(configuration) = configuration {
        let (index, header, _) = checksum_field(&configuration.algorithm)?;
        let has_selected = expected[index].is_some() || trailers.contains(&header);
        let selector_mismatch = !has_individual_checksum
            && algorithm.is_some_and(|value| value != configuration.algorithm.as_str());
        let requires_selected = has_individual_checksum
            || !trailers.is_empty()
            || configuration.checksum_type.as_str() == ChecksumType::COMPOSITE;
        if selector_mismatch || (requires_selected && !has_selected) {
            return Err(s3s::s3_error!(
                InvalidRequest,
                "part checksum does not match the multipart checksum configuration"
            ));
        }
        // FULL_OBJECT also needs a part checksum when the client sent none.
        enable_checksum(&mut hasher, configuration.algorithm.as_str())?;
    }
    Ok((hasher, trailers))
}

fn validate_input(input: &UploadPartInput) -> S3Result<(PartId, Option<u64>)> {
    if input.bucket.is_empty()
        || input.bucket.contains(['/', '\0'])
        || input.key.is_empty()
        || input.key.contains('\0')
        || !(1..=10_000).contains(&input.part_number)
    {
        return Err(s3s::s3_error!(
            InvalidArgument,
            "invalid bucket, key or part number"
        ));
    }
    reject_unsupported!(
        "UploadPart",
        input,
        expected_bucket_owner,
        request_payer,
        sse_customer_algorithm,
        sse_customer_key,
        sse_customer_key_md5,
    );
    let part_id = PartId::try_from(input.part_number).map_err(S3Error::internal_error)?;
    let length = input
        .content_length
        .map(u64::try_from)
        .transpose()
        .map_err(|error| s3s::s3_error!(error, InvalidArgument))?;
    if length.is_some_and(|length| length > MAX_PART_SIZE) {
        return Err(s3s::s3_error!(EntityTooLarge));
    }
    Ok((part_id, length))
}

fn check_chunk(length: u64, chunk_length: usize, expected: Option<u64>) -> S3Result<()> {
    let chunk_length = u64::try_from(chunk_length).map_err(S3Error::internal_error)?;
    let next = length
        .checked_add(chunk_length)
        .ok_or_else(|| s3s::s3_error!(EntityTooLarge))?;
    if next > MAX_PART_SIZE {
        return Err(s3s::s3_error!(EntityTooLarge));
    }
    if expected.is_some_and(|expected| next > expected) {
        return Err(s3s::s3_error!(
            IncompleteBody,
            "body exceeds declared length"
        ));
    }
    Ok(())
}

fn requested_checksums(input: &UploadPartInput) -> [Option<&str>; 10] {
    [
        input.checksum_crc32.as_deref(),
        input.checksum_crc32c.as_deref(),
        input.checksum_crc64nvme.as_deref(),
        input.checksum_md5.as_deref(),
        input.checksum_sha1.as_deref(),
        input.checksum_sha256.as_deref(),
        input.checksum_sha512.as_deref(),
        input.checksum_xxhash64.as_deref(),
        input.checksum_xxhash3.as_deref(),
        input.checksum_xxhash128.as_deref(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    use s3s::{S3ErrorCode, dto::ChecksumAlgorithm};

    fn request(input: UploadPartInput) -> S3Request<UploadPartInput> {
        S3Request {
            input,
            method: "PUT".parse().unwrap(),
            uri: "/".parse().unwrap(),
            headers: Default::default(),
            extensions: Default::default(),
            credentials: None,
            region: None,
            service: None,
            trailing_headers: None,
        }
    }

    const SHA256_ABC: &str = "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=";

    fn configuration(algorithm: &'static str, kind: &'static str) -> MultipartChecksum {
        MultipartChecksum {
            algorithm: ChecksumAlgorithm::from_static(algorithm),
            checksum_type: ChecksumType::from_static(kind),
        }
    }

    fn calculate(
        req: &S3Request<UploadPartInput>,
        configuration: Option<&MultipartChecksum>,
    ) -> S3Result<s3s::dto::Checksum> {
        let (mut hasher, trailers) = prepare_part_checksums(req, configuration)?;
        hasher.update(b"a");
        hasher.update(b"bc");
        verify_checksums(
            req,
            hasher,
            &trailers,
            requested_checksums(&req.input),
            req.input.content_md5.as_deref(),
        )
    }

    #[test]
    fn full_object_calculates_crc_without_a_client_value() -> S3Result<()> {
        for algorithm in ["CRC32", "CRC32C", "CRC64NVME"] {
            let req = request(UploadPartInput::default());
            let configuration = configuration(algorithm, "FULL_OBJECT");
            let actual = calculate(&req, Some(&configuration))?;
            let bytes = checksum_bytes(&actual, &configuration.algorithm)?;
            assert_eq!(bytes.len(), if algorithm == "CRC64NVME" { 8 } else { 4 });
        }
        Ok(())
    }

    #[test]
    fn composite_requires_its_checksum_and_honors_individual_header_precedence() -> S3Result<()> {
        let config = configuration("SHA256", "COMPOSITE");
        let mut req = request(UploadPartInput::default());
        assert_eq!(
            prepare_part_checksums(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::InvalidRequest
        );
        req.input.checksum_algorithm = Some(ChecksumAlgorithm::from_static("SHA1"));
        req.input.checksum_sha256 = Some(SHA256_ABC.to_owned());
        let actual = calculate(&req, Some(&config))?;
        assert_eq!(actual.checksum_sha256.as_deref(), Some(SHA256_ABC));
        req.input.checksum_sha256 = Some("invalid!".to_owned());
        assert_eq!(
            prepare_part_checksums(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::InvalidDigest
        );
        req.input.checksum_sha256 = Some(STANDARD.encode([0_u8; 32]));
        assert_eq!(
            calculate(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::BadDigest
        );
        Ok(())
    }

    #[test]
    fn session_algorithm_must_match_effective_headers_and_trailers() {
        let config = configuration("CRC32", "FULL_OBJECT");
        let mut req = request(UploadPartInput::default());
        req.input.checksum_sha256 = Some(SHA256_ABC.to_owned());
        assert_eq!(
            prepare_part_checksums(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::InvalidRequest
        );
        req.input.checksum_sha256 = None;
        req.input.checksum_algorithm = Some(ChecksumAlgorithm::from_static("SHA256"));
        assert_eq!(
            prepare_part_checksums(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::InvalidRequest
        );
        req.input.checksum_algorithm = None;
        req.headers
            .insert("x-amz-trailer", "x-amz-checksum-crc32".parse().unwrap());
        assert_eq!(
            prepare_part_checksums(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::InvalidRequest
        );
    }

    #[test]
    fn content_md5_remains_independent_and_legacy_sessions_do_not_invent_checksums() -> S3Result<()>
    {
        let mut req = request(UploadPartInput::default());
        let actual = calculate(&req, None)?;
        assert_eq!(actual, s3s::dto::Checksum::default());
        req.input.content_md5 = Some("kAFQmDzST7DWlj99KOF/cg==".to_owned());
        let actual = calculate(&req, None)?;
        assert!(actual.checksum_md5.is_none());
        let config = configuration("MD5", "COMPOSITE");
        assert_eq!(
            prepare_part_checksums(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::InvalidRequest
        );
        req.input.checksum_md5 = req.input.content_md5.clone();
        let actual = calculate(&req, Some(&config))?;
        assert_eq!(actual.checksum_md5, req.input.checksum_md5);
        req.input.content_md5 = Some(STANDARD.encode([0_u8; 16]));
        assert_eq!(
            calculate(&req, Some(&config))
                .err()
                .expect("expected checksum rejection")
                .code(),
            &S3ErrorCode::BadDigest
        );
        Ok(())
    }

    #[derive(Clone)]
    struct VerifyTrailers;

    #[async_trait::async_trait]
    impl s3s::S3 for VerifyTrailers {
        async fn upload_part(
            &self,
            mut req: S3Request<UploadPartInput>,
        ) -> S3Result<S3Response<UploadPartOutput>> {
            let config = configuration("SHA256", "COMPOSITE");
            let (mut hasher, trailers) = prepare_part_checksums(&req, Some(&config))?;
            let mut body = req.input.body.take().unwrap();
            while let Some(bytes) = body.next().await {
                hasher.update(&bytes.map_err(body_error)?);
            }
            let checksum = verify_checksums(
                &req,
                hasher,
                &trailers,
                requested_checksums(&req.input),
                None,
            )?;
            Ok(S3Response::new(UploadPartOutput {
                checksum_sha256: checksum.checksum_sha256,
                ..Default::default()
            }))
        }
    }

    #[tokio::test]
    async fn verified_trailers_are_checked_after_consuming_the_body()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let mut builder = s3s::service::S3ServiceBuilder::new(VerifyTrailers);
        builder.set_auth(s3s::auth::SimpleAuth::from_single("test", "test-secret"));
        let service = builder.build();
        for (value, expected_status) in [
            (SHA256_ABC.to_owned(), 200),
            (STANDARD.encode([0_u8; 32]), 400),
        ] {
            let body = format!("3\r\nabc\r\n0\r\nx-amz-checksum-sha256:{value}\r\n\r\n");
            let mut req = s3s::HttpRequest::new(s3s::Body::from(Bytes::from(body)));
            *req.method_mut() = "PUT".parse()?;
            *req.uri_mut() = "/bucket/key?partNumber=1&uploadId=upload".parse()?;
            req.headers_mut().insert("host", "localhost".parse()?);
            req.headers_mut().insert(
                "x-amz-content-sha256",
                "STREAMING-UNSIGNED-PAYLOAD-TRAILER".parse()?,
            );
            req.headers_mut()
                .insert("x-amz-decoded-content-length", "3".parse()?);
            req.headers_mut()
                .insert("content-encoding", "aws-chunked".parse()?);
            req.headers_mut()
                .insert("x-amz-trailer", "x-amz-checksum-sha256".parse()?);
            let mut formatted = Vec::new();
            s3s::dto::Timestamp::from(std::time::SystemTime::now())
                .format(s3s::dto::TimestampFormat::DateTime, &mut formatted)?;
            let timestamp = format!(
                "{}Z",
                String::from_utf8(formatted)?[..19].replace(['-', ':'], "")
            );
            req.headers_mut().insert("x-amz-date", timestamp.parse()?);
            let date = s3s_sigv4::AmzDate::parse(&timestamp)?;
            let mut headers: Vec<_> = req
                .headers()
                .iter()
                .map(|(name, value)| (name.as_str(), value.to_str().unwrap()))
                .collect();
            headers.sort_unstable();
            let canonical = s3s_sigv4::create_canonical_request(
                "PUT",
                "/bucket/key",
                &[("partNumber", "1"), ("uploadId", "upload")],
                &headers,
                s3s_sigv4::Payload::UnsignedMultipleChunksWithTrailer,
            );
            let to_sign = s3s_sigv4::create_string_to_sign(&canonical, &date, "us-east-1", "s3");
            let signature =
                s3s_sigv4::calculate_signature(&to_sign, "test-secret", &date, "us-east-1", "s3");
            let signed_headers = headers
                .iter()
                .map(|(name, _)| *name)
                .collect::<Vec<_>>()
                .join(";");
            let authorization = format!(
                "AWS4-HMAC-SHA256 Credential=test/{}/us-east-1/s3/aws4_request, SignedHeaders={signed_headers}, Signature={signature}",
                date.fmt_date()
            );
            req.headers_mut()
                .insert("authorization", authorization.parse()?);
            let response = service.call(req).await?;
            let status = response.status().as_u16();
            if status != expected_status {
                let mut body = response.into_body();
                let mut bytes = Vec::new();
                while let Some(chunk) = body.next().await {
                    bytes.extend_from_slice(&chunk?);
                }
                panic!(
                    "expected status {expected_status}, got {status}: {}",
                    String::from_utf8_lossy(&bytes)
                );
            }
            if expected_status == 200 {
                assert_eq!(
                    response.headers().get("x-amz-checksum-sha256").unwrap(),
                    SHA256_ABC
                );
            }
        }
        Ok(())
    }

    #[test]
    fn part_bounds_and_lengths() -> S3Result<()> {
        let mut input = UploadPartInput {
            bucket: "bucket".to_owned(),
            key: "key".to_owned(),
            ..Default::default()
        };
        for number in [-1, 0, 10_001] {
            input.part_number = number;
            if validate_input(&input).is_ok() {
                return Err(s3s::s3_error!(
                    InternalError,
                    "invalid part number accepted"
                ));
            }
        }
        for number in [1, 10_000] {
            input.part_number = number;
            validate_input(&input)?;
        }
        check_chunk(MAX_PART_SIZE, 0, None)?;
        if check_chunk(MAX_PART_SIZE, 1, None).is_ok() || check_chunk(0, 1, Some(0)).is_ok() {
            return Err(s3s::s3_error!(
                InternalError,
                "invalid part length accepted"
            ));
        }
        Ok(())
    }
}
