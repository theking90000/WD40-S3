use access_controller::Action;
use blob_system::{BlobId, BytesFrameAllocator};
use bytes::Bytes;
use futures_util::{StreamExt, io::AsyncWriteExt};
use s3s::{
    S3Error, S3ErrorCode, S3Request, S3Response, S3Result, StdError,
    dto::{Checksum, PutObjectInput, PutObjectOutput, StorageClass, StreamingBlob},
    stream::{aws_chunked_stream::AwsChunkedStreamError, upload_stream::UploadStreamError},
};

use crate::{S3Adapter, access::S3Access, metadata, to_key};

use crate::checksum::{prepare_checksums, verify_checksums};

pub(crate) async fn put_object_access(
    access: &S3Access,
    req: &mut S3Request<PutObjectInput>,
) -> S3Result<()> {
    access
        .authorize(req.credentials.as_ref(), &to_key!(req.input), Action::Write)
        .await
}

pub(crate) async fn put_object(
    adapter: &S3Adapter,
    mut req: S3Request<PutObjectInput>,
    #[cfg(feature = "metrics")] mut metrics: Option<crate::metrics::RequestMetrics>,
) -> S3Result<S3Response<PutObjectOutput>> {
    let expected_length = validate_input(&req.input)?;
    let (blob_id, length, checksum) = write_blob(
        adapter,
        &mut req,
        expected_length,
        #[cfg(feature = "metrics")]
        &mut metrics,
    )
    .await?;

    let key = to_key!(req.input);
    let mut object_metadata = req
        .input
        .metadata
        .unwrap_or_default()
        .into_iter()
        .collect::<object_registry::Metadata>();

    object_metadata.insert("size".to_owned(), length.to_string());
    object_metadata.insert(
        "content-type".to_owned(),
        req.input
            .content_type
            .unwrap_or_else(|| "application/octet-stream".to_owned()),
    );

    metadata::set_stored_credential(
        &mut object_metadata,
        req.credentials
            .as_ref()
            .map(|credential| credential.access_key.as_str()),
    );
    metadata::set_last_modified(&mut object_metadata)?;
    let version_id = adapter
        .store_object(
            &key,
            blob_id,
            object_metadata,
            #[cfg(feature = "metrics")]
            &mut metrics,
        )
        .await?
        .version_id;

    success!(metrics);

    Ok(S3Response::new(PutObjectOutput {
        e_tag: Some(metadata::etag_from_version(version_id)),
        version_id: Some(version_id.to_string()),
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

async fn write_blob(
    adapter: &S3Adapter,
    req: &mut S3Request<PutObjectInput>,
    expected_length: Option<u64>,
    #[cfg(feature = "metrics")] metrics: &mut Option<crate::metrics::RequestMetrics>,
) -> S3Result<(BlobId, u64, Checksum)> {
    let (mut hasher, trailer_names) = prepare_checksums(
        req,
        req.input
            .checksum_algorithm
            .as_ref()
            .map(|value| value.as_str()),
        requested_checksums(&req.input),
        req.input.content_md5.as_deref(),
    )?;
    let mut body = req
        .input
        .body
        .take()
        .unwrap_or_else(|| StreamingBlob::from_bytes(Bytes::new()));

    let first = loop {
        let chunk = body.next().await.transpose().map_err(body_error)?;
        #[cfg(feature = "metrics")]
        if let (Some(metrics), Some(data)) = (metrics.as_mut(), chunk.as_ref()) {
            metrics
                .add_uploaded_bytes(data.len())
                .map_err(S3Error::internal_error)?;
        }
        match chunk {
            Some(data) if data.is_empty() => continue,
            first => break first,
        }
    };

    let (blob_id, parts, length, checksum) = if let Some(first) = first {
        check_chunk(0, first.len(), expected_length)?;

        let mut scheduler = adapter.config.scheduler;
        let frame_size =
            usize::try_from(adapter.config.writer.frame_size).map_err(S3Error::internal_error)?;
        let mut allocator =
            BytesFrameAllocator::new(frame_size).map_err(S3Error::internal_error)?;

        let blob_id = adapter
            .blobs
            .create()
            .await
            .map_err(S3Error::internal_error)?;
        let mut writer = adapter
            .blobs
            .write_part(
                blob_id,
                1,
                adapter.config.writer,
                &mut allocator,
                &adapter.budget,
                &mut scheduler,
            )
            .await
            .map_err(S3Error::internal_error)?;

        let mut chunk = Some(first);

        while let Some(data) = chunk {
            if !data.is_empty() {
                writer
                    .write_all(&data)
                    .await
                    .map_err(S3Error::internal_error)?;
                hasher.update(&data);
            }
            drop(data);

            // Progress backend operations while the client is sending the next
            // chunk. Cancelling progress preserves operations in the writer.
            let next = tokio::select! {
                biased;
                result = writer.progress() => {
                    result.map_err(S3Error::internal_error)?;
                    return Err(s3s::s3_error!(InternalError, "writer progress completed unexpectedly"));
                }
                next = body.next() => next,
            };

            chunk = next.transpose().map_err(body_error)?;
            if let Some(data) = &chunk {
                #[cfg(feature = "metrics")]
                if let Some(metrics) = metrics.as_mut() {
                    metrics
                        .add_uploaded_bytes(data.len())
                        .map_err(S3Error::internal_error)?;
                }
                check_chunk(writer.length(), data.len(), expected_length)?;
            }
        }

        // EOF matters even after all announced bytes were received: signature
        // verification and trailers can still fail on the final stream poll.
        let length = writer.length();
        check_length(length, expected_length)?;

        let checksum = verify_checksums(
            req,
            hasher,
            &trailer_names,
            requested_checksums(&req.input),
            req.input.content_md5.as_deref(),
        )?;

        writer.close().await.map_err(S3Error::internal_error)?;
        drop(writer);

        (blob_id, vec![1], length, checksum)
    } else {
        check_length(0, expected_length)?;
        let checksum = verify_checksums(
            req,
            hasher,
            &trailer_names,
            requested_checksums(&req.input),
            req.input.content_md5.as_deref(),
        )?;
        let blob_id = adapter
            .blobs
            .create()
            .await
            .map_err(S3Error::internal_error)?;
        (blob_id, Vec::new(), 0, checksum)
    };

    // Registry operations are not a distributed transaction. Errors can leave
    // persisted storage behind; a store flush error does not imply rollback.
    let finalized_length = adapter
        .blobs
        .finalize(blob_id, parts)
        .await
        .map_err(S3Error::internal_error)?;

    if finalized_length != length {
        return Err(s3s::s3_error!(
            InternalError,
            "finalized blob length mismatch"
        ));
    }
    Ok((blob_id, finalized_length, checksum))
}

fn validate_input(input: &PutObjectInput) -> S3Result<Option<u64>> {
    if input.bucket.is_empty()
        || input.bucket.contains(['/', '\0'])
        || input.key.is_empty()
        || input.key.contains('\0')
    {
        return Err(s3s::s3_error!(InvalidArgument, "invalid bucket or key"));
    }

    if input.metadata.as_ref().is_some_and(|metadata| {
        metadata
            .keys()
            .any(|key| key.is_empty() || key.contains('\0') || metadata::is_reserved_key(key))
    }) {
        return Err(s3s::s3_error!(
            InvalidArgument,
            "invalid or reserved metadata key"
        ));
    }
    validate_options(input)?;

    input
        .content_length
        .map(u64::try_from)
        .transpose()
        .map_err(|error| s3s::s3_error!(error, InvalidArgument))
}

pub(super) fn validate_acl(acl: Option<&s3s::dto::ObjectCannedACL>) -> s3s::S3Result<()> {
    match acl.map(s3s::dto::ObjectCannedACL::as_str) {
        None | Some(s3s::dto::ObjectCannedACL::BUCKET_OWNER_FULL_CONTROL) => Ok(()),
        Some(_) => Err(s3s::s3_error!(AccessControlListNotSupported)),
    }
}

fn validate_options(input: &PutObjectInput) -> S3Result<()> {
    validate_acl(input.acl.as_ref())?;
    reject_unsupported!(
        "PutObject",
        input,
        bucket_key_enabled,
        cache_control,
        content_disposition,
        content_language,
        expected_bucket_owner,
        expires,
        grant_full_control,
        grant_read,
        grant_read_acp,
        grant_write_acp,
        // Conditional writes.
        if_match,
        if_none_match,
        // Object retention.
        object_lock_legal_hold_status,
        object_lock_mode,
        object_lock_retain_until_date,
        request_payer,
        // Server-side encryption.
        server_side_encryption,
        sse_customer_algorithm,
        sse_customer_key,
        sse_customer_key_md5,
        ssekms_encryption_context,
        ssekms_key_id,
        tagging,
        website_redirect_location,
        write_offset_bytes,
    );

    // Only the default storage class and transport encoding are supported.
    reject_unsupported!(
        "PutObject";
        storage_class => input
            .storage_class
            .as_ref()
            .is_some_and(|value| value.as_str() != StorageClass::STANDARD),
        content_encoding => input.content_encoding.as_ref().is_some_and(|value| {
            value
                .split(',')
                .any(|encoding| !encoding.trim().eq_ignore_ascii_case("aws-chunked"))
        }),
    );

    Ok(())
}

fn check_chunk(length: u64, chunk_length: usize, expected: Option<u64>) -> S3Result<()> {
    let chunk_length = u64::try_from(chunk_length).map_err(S3Error::internal_error)?;
    let next_length = length
        .checked_add(chunk_length)
        .ok_or_else(|| s3s::s3_error!(EntityTooLarge))?;

    if expected.is_some_and(|expected| next_length > expected) {
        return Err(s3s::s3_error!(
            IncompleteBody,
            "body exceeds declared length"
        ));
    }

    metadata::content_length(next_length)?;
    Ok(())
}

pub(super) fn check_length(length: u64, expected: Option<u64>) -> S3Result<()> {
    if expected.is_some_and(|expected| length != expected) {
        return Err(s3s::s3_error!(
            IncompleteBody,
            "body does not match declared length"
        ));
    }
    Ok(())
}

pub(super) fn body_error(error: StdError) -> S3Error {
    let error = match error.downcast::<S3Error>() {
        Ok(error) => return *error,
        Err(error) => error,
    };

    // ponytail: S3S exposes verification errors directly on the body stream.
    let code = if let Some(error) = error.downcast_ref::<AwsChunkedStreamError>() {
        error.to_s3_error_code()
    } else if let Some(error) = error.downcast_ref::<UploadStreamError>() {
        error.to_s3_error_code()
    } else {
        S3ErrorCode::InvalidRequest
    };

    S3Error::with_source(code, error)
}

fn requested_checksums(input: &PutObjectInput) -> [Option<&str>; 10] {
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
    use crate::checksum::validate_digest;
    use base64::{Engine as _, engine::general_purpose::STANDARD};

    #[test]
    fn body_errors_and_digest_bounds() -> S3Result<()> {
        let errors: [(StdError, S3ErrorCode); 3] = [
            (
                Box::new(s3s::s3_error!(AccessDenied)),
                S3ErrorCode::AccessDenied,
            ),
            (
                Box::new(AwsChunkedStreamError::SignatureMismatch),
                S3ErrorCode::SignatureDoesNotMatch,
            ),
            (
                Box::new(UploadStreamError::Incomplete),
                S3ErrorCode::IncompleteBody,
            ),
        ];
        for (error, expected) in errors {
            if body_error(error).code() != &expected {
                return Err(s3s::s3_error!(InternalError, "body error code changed"));
            }
        }
        validate_digest(&STANDARD.encode([0_u8; 64]), 64)?;
        if validate_digest(&STANDARD.encode([0_u8; 65]), 64).is_ok()
            || validate_digest("invalid!", 4).is_ok()
        {
            return Err(s3s::s3_error!(InternalError, "invalid digest accepted"));
        }
        Ok(())
    }
}
