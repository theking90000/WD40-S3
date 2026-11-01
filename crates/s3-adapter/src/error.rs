//! Converts registry errors to S3 errors while preserving their causes.

use s3s::S3Error;

pub(crate) fn object_registry_error(error: object_registry::Error) -> S3Error {
    match error {
        error @ object_registry::Error::ObjectNotFound(_) => {
            s3s::s3_error!(error, NoSuchKey)
        }
        error @ object_registry::Error::VersionNotFound { .. } => {
            s3s::s3_error!(error, NoSuchVersion)
        }
        error @ (object_registry::Error::InvalidKey
        | object_registry::Error::InvalidPrefix
        | object_registry::Error::InvalidLimit
        | object_registry::Error::InvalidCursor) => {
            s3s::s3_error!(error, InvalidArgument)
        }
        error => S3Error::internal_error(error),
    }
}

pub(crate) fn multipart_registry_error(error: s3_multipart_registry::Error) -> S3Error {
    match error {
        error @ s3_multipart_registry::Error::UploadNotFound(_) => {
            s3s::s3_error!(error, NoSuchUpload)
        }
        error @ (s3_multipart_registry::Error::InvalidUploadId
        | s3_multipart_registry::Error::InvalidBucket
        | s3_multipart_registry::Error::InvalidPrefix
        | s3_multipart_registry::Error::InvalidCursor
        | s3_multipart_registry::Error::InvalidLimit) => {
            s3s::s3_error!(error, InvalidArgument)
        }
        error => S3Error::internal_error(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_multipart_sessions_are_distinguished_from_storage_conflicts() {
        let id = s3_multipart_registry::MultipartUploadId::new("a".repeat(32)).unwrap();
        assert_eq!(
            multipart_registry_error(s3_multipart_registry::Error::UploadNotFound(id)).code(),
            &s3s::S3ErrorCode::NoSuchUpload
        );
        assert_eq!(
            multipart_registry_error(s3_multipart_registry::Error::ChecksumConflict(
                s3_multipart_registry::PartReference {
                    part_number: 1,
                    stream_id: 1
                }
            ))
            .code(),
            &s3s::S3ErrorCode::InternalError
        );
    }
}
