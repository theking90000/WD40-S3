//! Interprets the object metadata conventions used by the adapters.

use std::time::SystemTime;

use object_registry::{Metadata, VersionId};
use s3s::{
    S3Error, S3Result,
    dto::{ChecksumAlgorithm, ChecksumType, ETag, Timestamp, TimestampFormat},
};

const STORED_CREDENTIAL_KEY: &str = "wd40-credential-id";
const MULTIPART_CHECKSUM_ALGORITHM_KEY: &str = "wd40-multipart-checksum-algorithm";
const MULTIPART_CHECKSUM_TYPE_KEY: &str = "wd40-multipart-checksum-type";
const OBJECT_CHECKSUM_ALGORITHM_KEY: &str = "wd40-checksum-algorithm";
const OBJECT_CHECKSUM_TYPE_KEY: &str = "wd40-checksum-type";
const OBJECT_CHECKSUM_VALUE_KEY: &str = "wd40-checksum-value";
pub(crate) const UNAUTHENTICATED_CREDENTIAL: &str = "unauthenticated";

pub(crate) fn is_reserved_key(key: &str) -> bool {
    [
        "size",
        "content-type",
        "last-modified",
        STORED_CREDENTIAL_KEY,
        MULTIPART_CHECKSUM_ALGORITHM_KEY,
        MULTIPART_CHECKSUM_TYPE_KEY,
        OBJECT_CHECKSUM_ALGORITHM_KEY,
        OBJECT_CHECKSUM_TYPE_KEY,
        OBJECT_CHECKSUM_VALUE_KEY,
    ]
    .iter()
    .any(|reserved| key.eq_ignore_ascii_case(reserved))
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(crate) struct MultipartChecksum {
    pub algorithm: ChecksumAlgorithm,
    pub checksum_type: ChecksumType,
}

fn resolve_multipart_checksum(
    algorithm: Option<&str>,
    checksum_type: Option<&str>,
) -> S3Result<Option<MultipartChecksum>> {
    let Some(algorithm) = algorithm else {
        if checksum_type.is_some() {
            return Err(s3s::s3_error!(
                InvalidArgument,
                "checksum type requires a checksum algorithm"
            ));
        }
        // Preserve uploads that did not opt into multipart checksums.
        return Ok(None);
    };
    let default_type = match algorithm {
        ChecksumAlgorithm::CRC64NVME => ChecksumType::FULL_OBJECT,
        ChecksumAlgorithm::CRC32
        | ChecksumAlgorithm::CRC32C
        | ChecksumAlgorithm::MD5
        | ChecksumAlgorithm::SHA1
        | ChecksumAlgorithm::SHA256
        | ChecksumAlgorithm::SHA512
        | ChecksumAlgorithm::XXHASH64
        | ChecksumAlgorithm::XXHASH3
        | ChecksumAlgorithm::XXHASH128 => ChecksumType::COMPOSITE,
        _ => {
            return Err(s3s::s3_error!(
                NotImplemented,
                "unsupported checksum algorithm"
            ));
        }
    };
    let checksum_type = checksum_type.unwrap_or(default_type);
    match checksum_type {
        ChecksumType::COMPOSITE if algorithm != ChecksumAlgorithm::CRC64NVME => {}
        ChecksumType::FULL_OBJECT
            if matches!(
                algorithm,
                ChecksumAlgorithm::CRC32 | ChecksumAlgorithm::CRC32C | ChecksumAlgorithm::CRC64NVME
            ) => {}
        _ => {
            return Err(s3s::s3_error!(
                InvalidArgument,
                "invalid checksum type for multipart checksum algorithm"
            ));
        }
    }
    Ok(Some(MultipartChecksum {
        algorithm: ChecksumAlgorithm::from(algorithm.to_owned()),
        checksum_type: ChecksumType::from(checksum_type.to_owned()),
    }))
}

/// Validates and stores the resolved configuration using session-only keys.
pub(crate) fn set_multipart_checksum(
    metadata: &mut Metadata,
    algorithm: Option<&ChecksumAlgorithm>,
    checksum_type: Option<&ChecksumType>,
) -> S3Result<()> {
    let checksum = resolve_multipart_checksum(
        algorithm.map(ChecksumAlgorithm::as_str),
        checksum_type.map(ChecksumType::as_str),
    )?;
    strip_multipart_checksum(metadata);
    if let Some(checksum) = checksum {
        metadata.insert(
            MULTIPART_CHECKSUM_ALGORITHM_KEY.to_owned(),
            checksum.algorithm.as_str().to_owned(),
        );
        metadata.insert(
            MULTIPART_CHECKSUM_TYPE_KEY.to_owned(),
            checksum.checksum_type.as_str().to_owned(),
        );
    }
    Ok(())
}

/// Missing keys denote a session without checksum configuration.
/// Legacy sessions could already contain these names as user metadata. Such
/// sessions are ambiguous and must be audited before using this reader on them.
pub(crate) fn multipart_checksum(metadata: &Metadata) -> S3Result<Option<MultipartChecksum>> {
    let algorithm = metadata.get(MULTIPART_CHECKSUM_ALGORITHM_KEY);
    let checksum_type = metadata.get(MULTIPART_CHECKSUM_TYPE_KEY);
    match (algorithm, checksum_type) {
        (None, None) => Ok(None),
        (Some(algorithm), Some(checksum_type)) => {
            resolve_multipart_checksum(Some(algorithm), Some(checksum_type)).map_err(|_| {
                s3s::s3_error!(
                    InternalError,
                    "invalid stored multipart checksum configuration"
                )
            })
        }
        _ => Err(s3s::s3_error!(
            InternalError,
            "incomplete stored multipart checksum configuration"
        )),
    }
}

/// Removes session configuration before publishing metadata on an object.
pub(crate) fn strip_multipart_checksum(metadata: &mut Metadata) {
    metadata.retain(|key, _| {
        !key.eq_ignore_ascii_case(MULTIPART_CHECKSUM_ALGORITHM_KEY)
            && !key.eq_ignore_ascii_case(MULTIPART_CHECKSUM_TYPE_KEY)
    });
}

/// The final value includes its part-count suffix for a composite checksum.
pub(crate) fn set_object_checksum(
    metadata: &mut Metadata,
    configuration: &MultipartChecksum,
    value: &str,
) {
    strip_object_checksum(metadata);
    metadata.insert(
        OBJECT_CHECKSUM_ALGORITHM_KEY.to_owned(),
        configuration.algorithm.as_str().to_owned(),
    );
    metadata.insert(
        OBJECT_CHECKSUM_TYPE_KEY.to_owned(),
        configuration.checksum_type.as_str().to_owned(),
    );
    metadata.insert(OBJECT_CHECKSUM_VALUE_KEY.to_owned(), value.to_owned());
}

/// Internal checksum fields must never become user metadata headers.
pub(crate) fn strip_object_checksum(metadata: &mut Metadata) {
    metadata.retain(|key, _| {
        !key.eq_ignore_ascii_case(OBJECT_CHECKSUM_ALGORITHM_KEY)
            && !key.eq_ignore_ascii_case(OBJECT_CHECKSUM_TYPE_KEY)
            && !key.eq_ignore_ascii_case(OBJECT_CHECKSUM_VALUE_KEY)
    });
}

/// Persists attribution even when metrics collection is disabled.
pub(crate) fn set_stored_credential(metadata: &mut Metadata, credential: Option<&str>) {
    strip_stored_credential(metadata);
    metadata.insert(
        STORED_CREDENTIAL_KEY.to_owned(),
        credential.unwrap_or(UNAUTHENTICATED_CREDENTIAL).to_owned(),
    );
}

/// None denotes a legacy unknown attribution, not an anonymous publisher.
#[cfg(feature = "metrics")]
pub(crate) fn stored_credential(metadata: &Metadata) -> Option<&str> {
    metadata.get(STORED_CREDENTIAL_KEY).map(String::as_str)
}

pub(crate) fn strip_stored_credential(metadata: &mut Metadata) {
    metadata.retain(|key, _| !key.eq_ignore_ascii_case(STORED_CREDENTIAL_KEY));
}

pub(crate) fn size(metadata: &Metadata) -> S3Result<u64> {
    metadata
        .get("size")
        .ok_or_else(|| s3s::s3_error!(InternalError, "missing object size metadata"))?
        .parse::<u64>()
        .map_err(S3Error::internal_error)
}

pub(crate) fn set_last_modified(metadata: &mut Metadata) -> S3Result<Timestamp> {
    let timestamp = Timestamp::from(SystemTime::now());
    let mut value = Vec::new();
    timestamp
        .format(TimestampFormat::DateTime, &mut value)
        .map_err(S3Error::internal_error)?;
    let value = String::from_utf8(value).map_err(S3Error::internal_error)?;
    // Return the persisted millisecond precision, including in CopyObject.
    let timestamp =
        Timestamp::parse(TimestampFormat::DateTime, &value).map_err(S3Error::internal_error)?;
    metadata.insert("last-modified".to_owned(), value);
    Ok(timestamp)
}

pub(crate) fn take_last_modified(metadata: &mut Metadata) -> S3Result<Timestamp> {
    match metadata.remove("last-modified") {
        Some(value) => {
            Timestamp::parse(TimestampFormat::DateTime, &value).map_err(S3Error::internal_error)
        }
        // Legacy objects use September 10, 2025 at 12:23 UTC-6, or 18:23 UTC.
        None => Timestamp::parse(TimestampFormat::DateTime, "2025-09-10T18:23:00.000Z")
            .map_err(S3Error::internal_error),
    }
}

pub(crate) fn take_size(metadata: &mut Metadata) -> S3Result<u64> {
    let value = size(metadata)?;
    metadata.remove("size");
    Ok(value)
}

pub(crate) fn content_length(size: u64) -> S3Result<i64> {
    i64::try_from(size).map_err(S3Error::internal_error)
}

pub(crate) fn take_content_type(metadata: &mut Metadata) -> S3Result<String> {
    metadata
        .remove("content-type")
        .ok_or_else(|| s3s::s3_error!(InternalError, "missing object content-type metadata"))
}

pub(crate) fn etag_from_version(version_id: VersionId) -> ETag {
    ETag::Strong(version_id.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use s3s::S3ErrorCode;

    #[test]
    fn completed_checksum_metadata_is_reserved_and_hidden_from_user_metadata() -> S3Result<()> {
        let mut metadata = Metadata::from([
            (
                "content-type".to_owned(),
                "application/octet-stream".to_owned(),
            ),
            ("checksum_algorithm".to_owned(), "user metadata".to_owned()),
        ]);
        let original = metadata.clone();
        set_multipart_checksum(
            &mut metadata,
            Some(&ChecksumAlgorithm::from_static("CRC32")),
            None,
        )?;
        let configuration = multipart_checksum(&metadata)?.unwrap();
        set_object_checksum(&mut metadata, &configuration, "value-2");
        strip_multipart_checksum(&mut metadata);
        assert_eq!(multipart_checksum(&metadata)?, None);
        assert_eq!(
            metadata
                .get(OBJECT_CHECKSUM_ALGORITHM_KEY)
                .map(String::as_str),
            Some("CRC32")
        );
        assert_eq!(
            metadata.get(OBJECT_CHECKSUM_TYPE_KEY).map(String::as_str),
            Some("COMPOSITE")
        );
        assert_eq!(
            metadata.get(OBJECT_CHECKSUM_VALUE_KEY).map(String::as_str),
            Some("value-2")
        );
        for key in [
            OBJECT_CHECKSUM_ALGORITHM_KEY,
            OBJECT_CHECKSUM_TYPE_KEY,
            OBJECT_CHECKSUM_VALUE_KEY,
        ] {
            assert!(is_reserved_key(key));
            let uppercase = key.to_ascii_uppercase();
            assert!(is_reserved_key(&uppercase));
            metadata.insert(uppercase, "old value".to_owned());
        }
        strip_object_checksum(&mut metadata);
        strip_object_checksum(&mut metadata);
        assert_eq!(metadata, original);
        Ok(())
    }

    #[test]
    fn multipart_checksum_algorithm_type_matrix_and_defaults() -> S3Result<()> {
        for (name, default_type, full_object, composite) in [
            ("CRC32", "COMPOSITE", true, true),
            ("CRC32C", "COMPOSITE", true, true),
            ("CRC64NVME", "FULL_OBJECT", true, false),
            ("MD5", "COMPOSITE", false, true),
            ("SHA1", "COMPOSITE", false, true),
            ("SHA256", "COMPOSITE", false, true),
            ("SHA512", "COMPOSITE", false, true),
            ("XXHASH64", "COMPOSITE", false, true),
            ("XXHASH3", "COMPOSITE", false, true),
            ("XXHASH128", "COMPOSITE", false, true),
        ] {
            let algorithm = ChecksumAlgorithm::from_static(name);
            let mut metadata = Metadata::new();
            set_multipart_checksum(&mut metadata, Some(&algorithm), None)?;
            let resolved = multipart_checksum(&metadata)?.expect("checksum configuration");
            assert_eq!(resolved.algorithm, algorithm);
            assert_eq!(resolved.checksum_type.as_str(), default_type);

            for (kind, supported) in [("FULL_OBJECT", full_object), ("COMPOSITE", composite)] {
                let checksum_type = ChecksumType::from_static(kind);
                let result =
                    set_multipart_checksum(&mut metadata, Some(&algorithm), Some(&checksum_type));
                if supported {
                    result?;
                    let resolved = multipart_checksum(&metadata)?.expect("checksum configuration");
                    assert_eq!(resolved.algorithm, algorithm);
                    assert_eq!(resolved.checksum_type, checksum_type);
                } else {
                    assert_eq!(result.unwrap_err().code(), &S3ErrorCode::InvalidArgument);
                }
            }
        }
        Ok(())
    }

    #[test]
    fn multipart_checksum_configuration_survives_serialization_and_strips_only_internal_keys()
    -> Result<(), Box<dyn std::error::Error>> {
        let original = Metadata::from([
            ("checksum_algorithm".to_owned(), "user value".to_owned()),
            ("content-type".to_owned(), "image/png".to_owned()),
        ]);
        let mut metadata = original.clone();
        assert_eq!(multipart_checksum(&metadata)?, None);
        set_multipart_checksum(&mut metadata, None, None)?;
        assert_eq!(metadata, original);

        let algorithm = ChecksumAlgorithm::from_static("SHA256");
        set_multipart_checksum(&mut metadata, Some(&algorithm), None)?;
        let upload = s3_multipart_registry::MultipartUpload {
            blob_id: 1,
            bucket: "bucket".to_owned(),
            key: "key".to_owned(),
            metadata,
        };
        let serialized = postcard::to_allocvec(&upload)?;
        let restored: s3_multipart_registry::MultipartUpload = postcard::from_bytes(&serialized)?;
        let mut restored = restored.metadata;
        let checksum = multipart_checksum(&restored)?.expect("stored checksum configuration");
        assert_eq!(checksum.algorithm, algorithm);
        assert_eq!(checksum.checksum_type.as_str(), "COMPOSITE");

        for key in [
            MULTIPART_CHECKSUM_ALGORITHM_KEY,
            MULTIPART_CHECKSUM_TYPE_KEY,
        ] {
            assert!(is_reserved_key(key));
            assert!(is_reserved_key(&key.to_ascii_uppercase()));
        }
        strip_multipart_checksum(&mut restored);
        strip_multipart_checksum(&mut restored);
        assert_eq!(restored, original);
        assert_eq!(multipart_checksum(&restored)?, None);
        Ok(())
    }

    #[test]
    fn invalid_multipart_checksum_requests_do_not_change_metadata() {
        for (algorithm, checksum_type, expected) in [
            (None, Some("FULL_OBJECT"), S3ErrorCode::InvalidArgument),
            (None, Some("COMPOSITE"), S3ErrorCode::InvalidArgument),
            (Some("unknown"), None, S3ErrorCode::NotImplemented),
            (Some(""), None, S3ErrorCode::NotImplemented),
            (
                Some("SHA256"),
                Some("unknown"),
                S3ErrorCode::InvalidArgument,
            ),
        ] {
            let algorithm = algorithm.map(ChecksumAlgorithm::from_static);
            let checksum_type = checksum_type.map(ChecksumType::from_static);
            let mut metadata = Metadata::from([("custom".to_owned(), "value".to_owned())]);
            let original = metadata.clone();
            let error =
                set_multipart_checksum(&mut metadata, algorithm.as_ref(), checksum_type.as_ref())
                    .unwrap_err();
            assert_eq!(error.code(), &expected);
            assert_eq!(metadata, original);
        }
    }

    #[test]
    fn malformed_stored_multipart_configuration_is_an_internal_error() {
        for entries in [
            vec![(MULTIPART_CHECKSUM_ALGORITHM_KEY, "SHA256")],
            vec![(MULTIPART_CHECKSUM_TYPE_KEY, "COMPOSITE")],
            vec![
                (MULTIPART_CHECKSUM_ALGORITHM_KEY, "SHA256"),
                (MULTIPART_CHECKSUM_TYPE_KEY, "FULL_OBJECT"),
            ],
            vec![
                (MULTIPART_CHECKSUM_ALGORITHM_KEY, "unknown"),
                (MULTIPART_CHECKSUM_TYPE_KEY, "COMPOSITE"),
            ],
        ] {
            let metadata = entries
                .into_iter()
                .map(|(key, value)| (key.to_owned(), value.to_owned()))
                .collect();
            let error = multipart_checksum(&metadata).unwrap_err();
            assert_eq!(error.code(), &S3ErrorCode::InternalError);
        }
    }
}
