use std::collections::BTreeMap;

use access_controller::Action;
use blob_system::{BlobPart, PartId};
use s3_multipart_registry::{MultipartUploadId, PartReference, traits::S3MultipartRegistry as _};
use s3s::{
    S3Error, S3Request, S3Response, S3Result,
    dto::{
        ChecksumType, CompleteMultipartUploadInput, CompleteMultipartUploadOutput, CompletedPart,
        ETag,
    },
};

use crate::{
    S3Adapter,
    access::S3Access,
    checksum, error,
    metadata::{self, MultipartChecksum},
    to_key,
};

const MIN_PART_SIZE: u64 = 5_242_880;
const MAX_PART_SIZE: u64 = 5_368_709_120;

#[derive(Debug)]
struct SelectedPart {
    id: PartId,
    e_tag: ETag,
    checksum: Option<Vec<u8>>,
}

pub(crate) async fn complete_multipart_upload_access(
    access: &S3Access,
    req: &mut S3Request<CompleteMultipartUploadInput>,
) -> S3Result<()> {
    access
        .authorize(req.credentials.as_ref(), &to_key!(req.input), Action::Write)
        .await
}

pub(crate) async fn complete_multipart_upload(
    adapter: &S3Adapter,
    req: S3Request<CompleteMultipartUploadInput>,
    #[cfg(feature = "metrics")] mut metrics: Option<crate::metrics::RequestMetrics>,
) -> S3Result<S3Response<CompleteMultipartUploadOutput>> {
    let mut input = req.input;
    let expected_size = validate_input(&input)?;
    let parts = input
        .multipart_upload
        .take()
        .and_then(|upload| upload.parts)
        .ok_or_else(|| s3s::s3_error!(InvalidRequest, "missing multipart parts"))?;

    let upload_id = input
        .upload_id
        .parse::<MultipartUploadId>()
        .map_err(|_| s3s::s3_error!(NoSuchUpload))?;
    let mut upload = adapter
        .multipart
        .get(&upload_id)
        .await
        .map_err(error::multipart_registry_error)?
        .ok_or_else(|| s3s::s3_error!(NoSuchUpload))?;
    if upload.bucket != input.bucket || upload.key != input.key {
        return Err(s3s::s3_error!(NoSuchUpload));
    }
    if !upload.metadata.contains_key("content-type") {
        return Err(s3s::s3_error!(
            InternalError,
            "missing object content-type metadata"
        ));
    }

    let configuration = metadata::multipart_checksum(&upload.metadata)?;
    let selected = validate_parts(parts, configuration.as_ref())?;
    validate_checksum_input(&input, configuration.as_ref())?;

    let registered = adapter
        .blobs
        .get_parts(upload.blob_id)
        .await
        .map_err(S3Error::internal_error)?;
    validate_stored_parts(&selected, &registered, expected_size)?;
    let final_checksum = if let Some(configuration) = &configuration {
        let references = selected
            .iter()
            .map(|part| {
                let stored = registered
                    .get(&part.id)
                    .ok_or_else(|| s3s::s3_error!(InvalidPart, "selected part disappeared"))?;
                Ok(PartReference {
                    part_number: u16::try_from(part.id).map_err(S3Error::internal_error)?,
                    stream_id: stored.stream_id,
                })
            })
            .collect::<S3Result<Vec<_>>>()?;
        let stored = adapter
            .multipart
            .get_part_checksums(&upload_id, &references)
            .await
            .map_err(error::multipart_registry_error)?;
        let value = calculate_checksum(&selected, &registered, configuration, &stored)?;
        let (index, _, _) = checksum::checksum_field(&configuration.algorithm)?;
        if let Some(expected) = input_checksums(&input)[index] {
            checksum::verify_complete_checksum(expected, &value, configuration, selected.len())?;
        }
        Some(value)
    } else {
        None
    };
    let snapshot = registered;

    let part_ids = selected.iter().map(|part| part.id).collect();
    let length = adapter
        .blobs
        .finalize(upload.blob_id, part_ids)
        .await
        .map_err(S3Error::internal_error)?;

    // Parts may have been replaced after the first read. Once finalized, their
    // references cannot change. Check them again before publishing the object.
    // A rejection here leaves the blob finalized and the session still present.
    let registered = adapter
        .blobs
        .get_parts(upload.blob_id)
        .await
        .map_err(S3Error::internal_error)?;
    let selected_length = validate_stored_parts(&selected, &registered, expected_size)?;
    validate_snapshot(&selected, &snapshot, &registered)?;
    if selected_length != length {
        return Err(s3s::s3_error!(
            InternalError,
            "finalized blob length mismatch"
        ));
    }
    drop(registered);

    metadata::strip_multipart_checksum(&mut upload.metadata);
    let response_checksum =
        if let (Some(configuration), Some(value)) = (&configuration, &final_checksum) {
            metadata::set_object_checksum(&mut upload.metadata, configuration, value);
            checksum::checksum_output(&configuration.algorithm, value)?
        } else {
            Default::default()
        };

    // Preserve initialization metadata. The completion request's Content-Type
    // describes its XML body, not the content type of the stored object.
    upload
        .metadata
        .insert("size".to_owned(), length.to_string());
    // Keep the initiation date, with completion time for older sessions.
    if !upload.metadata.contains_key("last-modified") {
        metadata::set_last_modified(&mut upload.metadata)?;
    }
    metadata::set_stored_credential(
        &mut upload.metadata,
        req.credentials
            .as_ref()
            .map(|credential| credential.access_key.as_str()),
    );
    let version_id = adapter
        .store_object(
            &to_key!(input),
            upload.blob_id,
            upload.metadata,
            #[cfg(feature = "metrics")]
            &mut metrics,
        )
        .await?
        .version_id;

    // These registries do not share a transaction. Flush failures can occur
    // after a commit, and a retry can publish another object version.
    adapter
        .multipart
        .remove(&upload_id)
        .await
        .map_err(S3Error::internal_error)?;

    success!(metrics);

    Ok(S3Response::new(CompleteMultipartUploadOutput {
        bucket: Some(input.bucket),
        key: Some(input.key),
        e_tag: Some(metadata::etag_from_version(version_id)),
        version_id: Some(version_id.to_string()),
        checksum_type: configuration.map(|value| value.checksum_type),
        checksum_crc32: response_checksum.checksum_crc32,
        checksum_crc32c: response_checksum.checksum_crc32c,
        checksum_crc64nvme: response_checksum.checksum_crc64nvme,
        checksum_md5: response_checksum.checksum_md5,
        checksum_sha1: response_checksum.checksum_sha1,
        checksum_sha256: response_checksum.checksum_sha256,
        checksum_sha512: response_checksum.checksum_sha512,
        checksum_xxhash64: response_checksum.checksum_xxhash64,
        checksum_xxhash3: response_checksum.checksum_xxhash3,
        checksum_xxhash128: response_checksum.checksum_xxhash128,
        ..Default::default()
    }))
}

fn validate_input(input: &CompleteMultipartUploadInput) -> S3Result<Option<u64>> {
    if input.bucket.is_empty()
        || input.bucket.contains(['/', '\0'])
        || input.key.is_empty()
        || input.key.contains('\0')
    {
        return Err(s3s::s3_error!(InvalidArgument, "invalid bucket or key"));
    }
    reject_unsupported!(
        "CompleteMultipartUpload",
        input,
        expected_bucket_owner,
        if_match,
        if_none_match,
        request_payer,
        sse_customer_algorithm,
        sse_customer_key,
        sse_customer_key_md5,
    );
    input
        .mpu_object_size
        .map(u64::try_from)
        .transpose()
        .map_err(|error| s3s::s3_error!(error, InvalidArgument))
}

fn validate_parts(
    parts: Vec<CompletedPart>,
    configuration: Option<&MultipartChecksum>,
) -> S3Result<Vec<SelectedPart>> {
    if parts.is_empty() || parts.len() > 10_000 {
        return Err(s3s::s3_error!(
            InvalidRequest,
            "invalid multipart part count"
        ));
    }
    let mut selected = Vec::with_capacity(parts.len());
    let mut previous = 0;
    for part in parts {
        let number = part
            .part_number
            .ok_or_else(|| s3s::s3_error!(InvalidPart, "missing part number"))?;
        if !(1..=10_000).contains(&number) {
            return Err(s3s::s3_error!(InvalidArgument, "invalid part number"));
        }
        if number <= previous {
            return Err(s3s::s3_error!(InvalidPartOrder));
        }
        if configuration
            .is_some_and(|value| value.checksum_type.as_str() == ChecksumType::COMPOSITE)
            && number != previous + 1
        {
            return Err(s3s::s3_error!(
                InvalidPartOrder,
                "composite part numbers must be consecutive from 1"
            ));
        }
        previous = number;
        let values = part_checksums(&part);
        let checksum = if let Some(configuration) = configuration {
            let (index, _, _) = checksum::checksum_field(&configuration.algorithm)?;
            validate_selected_fields(values, index)?;
            match values[index] {
                Some(value) => Some(checksum::decode_checksum(value, &configuration.algorithm)?),
                None if configuration.checksum_type.as_str() == ChecksumType::COMPOSITE => {
                    return Err(s3s::s3_error!(
                        InvalidRequest,
                        "missing composite part checksum"
                    ));
                }
                None => None,
            }
        } else {
            if values.iter().any(Option::is_some) {
                return Err(s3s::s3_error!(
                    NotImplemented,
                    "part checksums require multipart checksum configuration"
                ));
            }
            None
        };
        let e_tag = part
            .e_tag
            .filter(|value| matches!(value, ETag::Strong(_)))
            .ok_or_else(|| s3s::s3_error!(InvalidPart, "missing or weak part ETag"))?;
        let part_id =
            PartId::try_from(number).map_err(|error| s3s::s3_error!(error, InvalidArgument))?;
        selected.push(SelectedPart {
            id: part_id,
            e_tag,
            checksum,
        });
    }
    Ok(selected)
}

fn validate_stored_parts(
    selected: &[SelectedPart],
    registered: &BTreeMap<PartId, BlobPart>,
    expected_size: Option<u64>,
) -> S3Result<u64> {
    let last_part = selected.last().map(|part| part.id);
    let mut length = 0_u64;
    for selected in selected {
        let part_id = selected.id;
        let part = registered
            .get(&part_id)
            .ok_or_else(|| s3s::s3_error!(InvalidPart, "part {part_id} was not uploaded"))?;
        if !selected
            .e_tag
            .strong_cmp(&ETag::Strong(part.stream_id.to_string()))
        {
            return Err(s3s::s3_error!(
                InvalidPart,
                "part {part_id} ETag does not match"
            ));
        }
        if part.length > MAX_PART_SIZE {
            return Err(s3s::s3_error!(EntityTooLarge));
        }
        if Some(part_id) != last_part && part.length < MIN_PART_SIZE {
            return Err(s3s::s3_error!(EntityTooSmall));
        }
        length = length
            .checked_add(part.length)
            .ok_or_else(|| s3s::s3_error!(EntityTooLarge))?;
    }
    metadata::content_length(length)?;
    if expected_size.is_some_and(|expected| expected != length) {
        return Err(s3s::s3_error!(
            InvalidRequest,
            "multipart object size does not match"
        ));
    }
    Ok(length)
}

fn input_checksums(input: &CompleteMultipartUploadInput) -> [Option<&str>; 10] {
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

fn part_checksums(part: &CompletedPart) -> [Option<&str>; 10] {
    [
        part.checksum_crc32.as_deref(),
        part.checksum_crc32c.as_deref(),
        part.checksum_crc64nvme.as_deref(),
        part.checksum_md5.as_deref(),
        part.checksum_sha1.as_deref(),
        part.checksum_sha256.as_deref(),
        part.checksum_sha512.as_deref(),
        part.checksum_xxhash64.as_deref(),
        part.checksum_xxhash3.as_deref(),
        part.checksum_xxhash128.as_deref(),
    ]
}

fn validate_selected_fields(values: [Option<&str>; 10], selected: usize) -> S3Result<()> {
    if values
        .iter()
        .enumerate()
        .any(|(index, value)| index != selected && value.is_some())
    {
        return Err(s3s::s3_error!(
            InvalidRequest,
            "checksum algorithm differs from multipart configuration"
        ));
    }
    Ok(())
}

fn validate_checksum_input(
    input: &CompleteMultipartUploadInput,
    configuration: Option<&MultipartChecksum>,
) -> S3Result<()> {
    if let Some(configuration) = configuration {
        if input
            .checksum_type
            .as_ref()
            .is_some_and(|value| value != &configuration.checksum_type)
        {
            return Err(s3s::s3_error!(
                BadDigest,
                "checksum type differs from multipart configuration"
            ));
        }
        let (index, _, _) = checksum::checksum_field(&configuration.algorithm)?;
        validate_selected_fields(input_checksums(input), index)?;
    } else if input.checksum_type.is_some() || input_checksums(input).iter().any(Option::is_some) {
        return Err(s3s::s3_error!(
            NotImplemented,
            "completion checksums require multipart checksum configuration"
        ));
    }
    Ok(())
}

fn calculate_checksum(
    selected: &[SelectedPart],
    registered: &BTreeMap<PartId, BlobPart>,
    configuration: &MultipartChecksum,
    stored: &BTreeMap<PartReference, Vec<u8>>,
) -> S3Result<String> {
    let (_, _, expected_length) = checksum::checksum_field(&configuration.algorithm)?;
    let mut parts = Vec::with_capacity(selected.len());
    for selected in selected {
        let part = registered
            .get(&selected.id)
            .ok_or_else(|| s3s::s3_error!(InvalidPart, "missing selected part"))?;
        let reference = PartReference {
            part_number: u16::try_from(selected.id).map_err(S3Error::internal_error)?,
            stream_id: part.stream_id,
        };
        let value = stored.get(&reference).ok_or_else(|| {
            s3s::s3_error!(InvalidPart, "selected part checksum is not yet stored")
        })?;
        if value.len() != expected_length {
            return Err(s3s::s3_error!(
                InternalError,
                "invalid stored part checksum length"
            ));
        }
        if selected
            .checksum
            .as_ref()
            .is_some_and(|expected| expected != value)
        {
            return Err(s3s::s3_error!(
                BadDigest,
                "part checksum does not match uploaded part"
            ));
        }
        parts.push((value.as_slice(), part.length));
    }
    checksum::complete_checksum(configuration, parts)
}

fn validate_snapshot(
    selected: &[SelectedPart],
    before: &BTreeMap<PartId, BlobPart>,
    after: &BTreeMap<PartId, BlobPart>,
) -> S3Result<()> {
    if selected
        .iter()
        .any(|part| before.get(&part.id) != after.get(&part.id))
    {
        return Err(s3s::s3_error!(
            InvalidPart,
            "selected part changed during finalization"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use s3s::S3ErrorCode;
    use s3s::dto::ChecksumAlgorithm;

    fn configuration(kind: &'static str) -> MultipartChecksum {
        MultipartChecksum {
            algorithm: ChecksumAlgorithm::from_static("CRC32"),
            checksum_type: ChecksumType::from_static(kind),
        }
    }

    fn completed_part(number: i32, value: Option<&str>) -> CompletedPart {
        CompletedPart {
            part_number: Some(number),
            e_tag: Some(ETag::Strong((40 + number).to_string())),
            checksum_crc32: value.map(str::to_owned),
            ..Default::default()
        }
    }

    #[test]
    fn composite_parts_require_consecutive_numbers_and_selected_checksums() -> S3Result<()> {
        let config = configuration("COMPOSITE");
        let crc = "y/Q5Jg==";
        let selected = validate_parts(
            vec![completed_part(1, Some(crc)), completed_part(2, Some(crc))],
            Some(&config),
        )?;
        assert_eq!(
            selected[0].checksum.as_deref(),
            Some(&[0xcb, 0xf4, 0x39, 0x26][..])
        );
        for parts in [
            vec![completed_part(2, Some(crc))],
            vec![completed_part(1, Some(crc)), completed_part(3, Some(crc))],
        ] {
            assert_eq!(
                validate_parts(parts, Some(&config)).unwrap_err().code(),
                &S3ErrorCode::InvalidPartOrder
            );
        }
        for (value, expected) in [
            (None, S3ErrorCode::InvalidRequest),
            (Some("!"), S3ErrorCode::InvalidDigest),
            (Some("YQ=="), S3ErrorCode::InvalidDigest),
        ] {
            assert_eq!(
                validate_parts(vec![completed_part(1, value)], Some(&config))
                    .unwrap_err()
                    .code(),
                &expected
            );
        }
        let mut wrong_algorithm = completed_part(1, Some(crc));
        wrong_algorithm.checksum_sha256 = Some("value".to_owned());
        assert_eq!(
            validate_parts(vec![wrong_algorithm], Some(&config))
                .unwrap_err()
                .code(),
            &S3ErrorCode::InvalidRequest
        );
        Ok(())
    }

    #[test]
    fn full_object_allows_optional_part_checksums_and_preserves_sparse_numbering() -> S3Result<()> {
        let config = configuration("FULL_OBJECT");
        let selected = validate_parts(
            vec![completed_part(2, None), completed_part(7, Some("y/Q5Jg=="))],
            Some(&config),
        )?;
        assert_eq!(selected[0].checksum, None);
        assert_eq!(selected[1].checksum.as_ref().map(Vec::len), Some(4));
        validate_parts(vec![completed_part(2, None), completed_part(7, None)], None)?;
        assert_eq!(
            validate_parts(vec![completed_part(1, Some("y/Q5Jg=="))], None)
                .unwrap_err()
                .code(),
            &S3ErrorCode::NotImplemented
        );
        Ok(())
    }

    #[test]
    fn completion_configuration_checks_type_algorithm_and_legacy_requests() -> S3Result<()> {
        let config = configuration("FULL_OBJECT");
        let mut input = CompleteMultipartUploadInput::default();
        validate_checksum_input(&input, Some(&config))?;
        validate_checksum_input(&input, None)?;
        input.checksum_type = Some(ChecksumType::from_static("COMPOSITE"));
        assert_eq!(
            validate_checksum_input(&input, Some(&config))
                .unwrap_err()
                .code(),
            &S3ErrorCode::BadDigest
        );
        input.checksum_type = Some(config.checksum_type.clone());
        input.checksum_crc32 = Some("y/Q5Jg==".to_owned());
        validate_checksum_input(&input, Some(&config))?;
        assert_eq!(
            validate_checksum_input(&input, None).unwrap_err().code(),
            &S3ErrorCode::NotImplemented
        );
        input.checksum_sha1 = Some("value".to_owned());
        assert_eq!(
            validate_checksum_input(&input, Some(&config))
                .unwrap_err()
                .code(),
            &S3ErrorCode::InvalidRequest
        );
        Ok(())
    }

    #[test]
    fn completion_uses_only_checksums_of_selected_streams_and_checks_client_values() -> S3Result<()>
    {
        let config = configuration("FULL_OBJECT");
        let mut selected = validate_parts(vec![completed_part(1, None)], Some(&config))?;
        let registered = BTreeMap::from([(
            1,
            BlobPart {
                stream_id: 41,
                length: 9,
            },
        )]);
        let reference = PartReference {
            part_number: 1,
            stream_id: 41,
        };
        let mut stored = BTreeMap::from([
            (reference, vec![0xcb, 0xf4, 0x39, 0x26]),
            (
                PartReference {
                    part_number: 1,
                    stream_id: 40,
                },
                vec![0; 4],
            ),
            (
                PartReference {
                    part_number: 2,
                    stream_id: 42,
                },
                vec![0; 4],
            ),
        ]);
        assert_eq!(
            calculate_checksum(&selected, &registered, &config, &stored)?,
            "y/Q5Jg=="
        );
        selected[0].checksum = Some(vec![0; 4]);
        assert_eq!(
            calculate_checksum(&selected, &registered, &config, &stored)
                .unwrap_err()
                .code(),
            &S3ErrorCode::BadDigest
        );
        selected[0].checksum = Some(vec![0xcb, 0xf4, 0x39, 0x26]);
        calculate_checksum(&selected, &registered, &config, &stored)?;
        stored.insert(reference, vec![0; 3]);
        assert_eq!(
            calculate_checksum(&selected, &registered, &config, &stored)
                .unwrap_err()
                .code(),
            &S3ErrorCode::InternalError
        );
        stored.remove(&reference);
        assert_eq!(
            calculate_checksum(&selected, &registered, &config, &stored)
                .unwrap_err()
                .code(),
            &S3ErrorCode::InvalidPart
        );
        Ok(())
    }

    #[test]
    fn snapshot_rejects_length_changes_even_when_total_length_is_unchanged() -> S3Result<()> {
        let selected =
            validate_parts(vec![completed_part(1, None), completed_part(2, None)], None)?;
        let before = BTreeMap::from([
            (
                1,
                BlobPart {
                    stream_id: 41,
                    length: MIN_PART_SIZE,
                },
            ),
            (
                2,
                BlobPart {
                    stream_id: 42,
                    length: 10,
                },
            ),
        ]);
        let mut after = before.clone();
        validate_snapshot(&selected, &before, &after)?;
        after.get_mut(&1).unwrap().length += 1;
        after.get_mut(&2).unwrap().length -= 1;
        assert_eq!(
            validate_stored_parts(&selected, &before, None)?,
            validate_stored_parts(&selected, &after, None)?
        );
        assert_eq!(
            validate_snapshot(&selected, &before, &after)
                .unwrap_err()
                .code(),
            &S3ErrorCode::InvalidPart
        );
        assert_eq!(
            validate_stored_parts(&selected, &before, Some(0))
                .unwrap_err()
                .code(),
            &S3ErrorCode::InvalidRequest
        );
        Ok(())
    }

    #[test]
    fn selected_parts_ignore_other_parts_and_only_the_last_may_be_small() -> S3Result<()> {
        let selected = validate_parts(
            vec![
                CompletedPart {
                    part_number: Some(2),
                    e_tag: Some(ETag::Strong("41".to_owned())),
                    ..Default::default()
                },
                CompletedPart {
                    part_number: Some(7),
                    e_tag: Some(ETag::Strong("42".to_owned())),
                    ..Default::default()
                },
            ],
            None,
        )?;
        let mut registered = BTreeMap::from([
            (
                1,
                BlobPart {
                    stream_id: 40,
                    length: MAX_PART_SIZE,
                },
            ),
            (
                2,
                BlobPart {
                    stream_id: 41,
                    length: MIN_PART_SIZE,
                },
            ),
            (
                7,
                BlobPart {
                    stream_id: 42,
                    length: 0,
                },
            ),
        ]);
        if validate_stored_parts(&selected, &registered, Some(MIN_PART_SIZE))? != MIN_PART_SIZE {
            return Err(s3s::s3_error!(
                InternalError,
                "unselected part affected size"
            ));
        }
        registered.insert(
            2,
            BlobPart {
                stream_id: 41,
                length: 0,
            },
        );
        if !matches!(
            validate_stored_parts(&selected, &registered, None),
            Err(error) if error.code() == &S3ErrorCode::EntityTooSmall
        ) {
            return Err(s3s::s3_error!(
                InternalError,
                "small non-final part accepted"
            ));
        }
        Ok(())
    }

    #[test]
    fn same_length_replacement_is_rejected_by_the_second_check() -> S3Result<()> {
        let selected = vec![SelectedPart {
            id: 1,
            e_tag: ETag::Strong("41".to_owned()),
            checksum: None,
        }];
        let mut registered = BTreeMap::from([(
            1,
            BlobPart {
                stream_id: 41,
                length: 3,
            },
        )]);
        validate_stored_parts(&selected, &registered, Some(3))?;
        registered.insert(
            1,
            BlobPart {
                stream_id: 42,
                length: 3,
            },
        );
        if !matches!(
            validate_stored_parts(&selected, &registered, Some(3)),
            Err(error) if error.code() == &S3ErrorCode::InvalidPart
        ) {
            return Err(s3s::s3_error!(InternalError, "replaced part ETag accepted"));
        }
        Ok(())
    }
}
