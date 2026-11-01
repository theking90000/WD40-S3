//! Protocol v1 and a service delegating to the injected registry enum.
use prost::Message;
use tonic::{Code, Status};

use crate::{
    BlobId, Cursor, Error, MultipartUpload, MultipartUploadId, PartReference, traits::validate_part,
};

pub mod proto {
    tonic::include_proto!("wd40.s3_multipart_registry.v1");
}

#[cfg(feature = "grpc-server")]
use crate::MAX_CHECKSUM_BATCH_SIZE;

pub const MAX_MESSAGE_SIZE: usize = 4 * 1024 * 1024;

pub(crate) fn decode_blob_id(bytes: &[u8]) -> Result<BlobId, Status> {
    let bytes: [u8; 16] = bytes
        .try_into()
        .map_err(|_| Status::invalid_argument("blob ID must contain exactly 16 bytes"))?;
    Ok(BlobId::from_be_bytes(bytes))
}

pub(crate) fn decode_upload(value: proto::MultipartUpload) -> Result<MultipartUpload, Status> {
    Ok(MultipartUpload {
        blob_id: decode_blob_id(&value.blob_id)?,
        bucket: value.bucket,
        key: value.key,
        metadata: value.metadata,
    })
}

pub(crate) fn encode_upload(value: MultipartUpload) -> proto::MultipartUpload {
    proto::MultipartUpload {
        blob_id: value.blob_id.to_be_bytes().to_vec(),
        bucket: value.bucket,
        key: value.key,
        metadata: value.metadata,
    }
}

pub(crate) fn encode_cursor(value: Cursor) -> proto::Cursor {
    proto::Cursor {
        bucket: value.bucket,
        prefix: value.prefix,
        key: value.key,
        upload_id: value.upload_id.map(|id| id.as_str().to_owned()),
    }
}

pub(crate) fn decode_cursor(value: proto::Cursor) -> Result<Cursor, Error> {
    Ok(Cursor {
        bucket: value.bucket,
        prefix: value.prefix,
        key: value.key,
        upload_id: value
            .upload_id
            .map(MultipartUploadId::new)
            .transpose()
            .map_err(|_| Error::InvalidCursor)?,
    })
}

pub(crate) fn encode_part(part: PartReference) -> proto::PartReference {
    proto::PartReference {
        part_number: u32::from(part.part_number),
        stream_id: part.stream_id.to_be_bytes().to_vec(),
    }
}

pub(crate) fn decode_part(part: proto::PartReference) -> Result<PartReference, Status> {
    let stream_id: [u8; 16] = part
        .stream_id
        .as_slice()
        .try_into()
        .map_err(|_| Status::invalid_argument("stream ID must contain exactly 16 bytes"))?;
    let part = PartReference {
        part_number: u16::try_from(part.part_number)
            .map_err(|_| Status::invalid_argument("invalid part number"))?,
        stream_id: u128::from_be_bytes(stream_id),
    };
    validate_part(&part).map_err(|error| Status::invalid_argument(error.to_string()))?;
    Ok(part)
}

#[cfg(feature = "grpc-server")]
pub(crate) fn into_status(error: Error) -> Status {
    use proto::registry_error::Kind;
    let mut details = proto::RegistryError::default();
    let (code, kind) = match &error {
        Error::BlobAlreadyExists(id) => {
            details.blob_id = id.to_be_bytes().to_vec();
            (Code::AlreadyExists, Kind::BlobAlreadyExists)
        }
        Error::UploadNotFound(id) => {
            details.upload_id = id.as_str().to_owned();
            (Code::NotFound, Kind::UploadNotFound)
        }
        Error::ChecksumConflict(part) => {
            details.part = Some(encode_part(*part));
            (Code::AlreadyExists, Kind::ChecksumConflict)
        }
        Error::InvalidBucket => (Code::InvalidArgument, Kind::InvalidBucket),
        Error::InvalidPrefix => (Code::InvalidArgument, Kind::InvalidPrefix),
        Error::InvalidCursor => (Code::InvalidArgument, Kind::InvalidCursor),
        Error::InvalidLimit => (Code::InvalidArgument, Kind::InvalidLimit),
        Error::InvalidPartNumber => (Code::InvalidArgument, Kind::InvalidPartNumber),
        Error::InvalidChecksum => (Code::InvalidArgument, Kind::InvalidChecksum),
        Error::InvalidChecksumBatch => (Code::InvalidArgument, Kind::InvalidChecksumBatch),
        Error::InvalidUploadId => return Status::invalid_argument("invalid upload ID"),
        Error::Rpc(status) => return status.clone(),
        #[cfg(feature = "grpc-client")]
        Error::Transport(_) => return Status::unavailable("upstream registry transport failed"),
        _ => return Status::internal("registry storage operation failed"),
    };
    details.kind = kind as i32;
    Status::with_details(code, error.to_string(), details.encode_to_vec().into())
}

#[cfg(feature = "grpc-client")]
pub(crate) fn from_status(status: Status) -> Error {
    use proto::registry_error::Kind;
    if let Ok(details) = proto::RegistryError::decode(status.details()) {
        match (status.code(), Kind::try_from(details.kind).ok()) {
            (Code::AlreadyExists, Some(Kind::BlobAlreadyExists)) => {
                if let Ok(blob_id) = decode_blob_id(&details.blob_id) {
                    return Error::BlobAlreadyExists(blob_id);
                }
            }
            (Code::NotFound, Some(Kind::UploadNotFound)) => {
                if let Ok(id) = MultipartUploadId::new(details.upload_id) {
                    return Error::UploadNotFound(id);
                }
            }
            (Code::AlreadyExists, Some(Kind::ChecksumConflict)) => {
                if let Some(part) = details.part.and_then(|part| decode_part(part).ok()) {
                    return Error::ChecksumConflict(part);
                }
            }
            (Code::InvalidArgument, Some(Kind::InvalidBucket)) => return Error::InvalidBucket,
            (Code::InvalidArgument, Some(Kind::InvalidPrefix)) => return Error::InvalidPrefix,
            (Code::InvalidArgument, Some(Kind::InvalidCursor)) => return Error::InvalidCursor,
            (Code::InvalidArgument, Some(Kind::InvalidLimit)) => return Error::InvalidLimit,
            (Code::InvalidArgument, Some(Kind::InvalidPartNumber)) => {
                return Error::InvalidPartNumber;
            }
            (Code::InvalidArgument, Some(Kind::InvalidChecksum)) => return Error::InvalidChecksum,
            (Code::InvalidArgument, Some(Kind::InvalidChecksumBatch)) => {
                return Error::InvalidChecksumBatch;
            }
            _ => {}
        }
    }
    Error::Rpc(status)
}

#[cfg(feature = "grpc-server")]
#[derive(Clone)]
pub struct GrpcService {
    registry: crate::S3MultipartRegistry,
}

#[cfg(feature = "grpc-server")]
impl GrpcService {
    pub fn new(registry: crate::S3MultipartRegistry) -> Self {
        Self { registry }
    }

    pub fn into_server(
        self,
    ) -> proto::s3_multipart_registry_server::S3MultipartRegistryServer<Self> {
        proto::s3_multipart_registry_server::S3MultipartRegistryServer::new(self)
            .max_decoding_message_size(MAX_MESSAGE_SIZE)
            .max_encoding_message_size(MAX_MESSAGE_SIZE)
    }
}

#[cfg(feature = "grpc-server")]
#[tonic::async_trait]
impl proto::s3_multipart_registry_server::S3MultipartRegistry for GrpcService {
    async fn create(
        &self,
        request: tonic::Request<proto::CreateRequest>,
    ) -> Result<tonic::Response<proto::CreateResponse>, Status> {
        use crate::traits::S3MultipartRegistry as _;
        let upload = request
            .into_inner()
            .upload
            .ok_or_else(|| Status::invalid_argument("missing multipart upload"))?;
        let id = self
            .registry
            .create(decode_upload(upload)?)
            .await
            .map_err(into_status)?;
        Ok(tonic::Response::new(proto::CreateResponse {
            upload_id: id.as_str().to_owned(),
        }))
    }

    async fn get(
        &self,
        request: tonic::Request<proto::UploadRequest>,
    ) -> Result<tonic::Response<proto::GetResponse>, Status> {
        use crate::traits::S3MultipartRegistry as _;
        let id = MultipartUploadId::new(request.into_inner().upload_id).map_err(into_status)?;
        let upload = self.registry.get(&id).await.map_err(into_status)?;
        Ok(tonic::Response::new(proto::GetResponse {
            upload: upload.map(encode_upload),
        }))
    }

    async fn list(
        &self,
        request: tonic::Request<proto::ListRequest>,
    ) -> Result<tonic::Response<proto::ListResponse>, Status> {
        use crate::traits::S3MultipartRegistry as _;
        let r = request.into_inner();
        let cursor = r
            .cursor
            .map(decode_cursor)
            .transpose()
            .map_err(into_status)?;
        let limit = r
            .limit
            .map(usize::try_from)
            .transpose()
            .map_err(|_| into_status(Error::InvalidLimit))?;
        let page = self
            .registry
            .list(&r.bucket, &r.prefix, cursor.as_ref(), limit)
            .await
            .map_err(into_status)?;
        Ok(tonic::Response::new(proto::ListResponse {
            records: page
                .records
                .into_iter()
                .map(|record| proto::UploadRecord {
                    upload_id: record.upload_id.as_str().to_owned(),
                    upload: Some(encode_upload(record.upload)),
                })
                .collect(),
            next_cursor: page.next_cursor.map(encode_cursor),
        }))
    }

    async fn save_part_checksum(
        &self,
        request: tonic::Request<proto::SavePartChecksumRequest>,
    ) -> Result<tonic::Response<proto::Empty>, Status> {
        use crate::traits::S3MultipartRegistry as _;
        let request = request.into_inner();
        let id = MultipartUploadId::new(request.upload_id).map_err(into_status)?;
        let part = decode_part(
            request
                .part
                .ok_or_else(|| Status::invalid_argument("missing part reference"))?,
        )?;
        self.registry
            .save_part_checksum(&id, part, request.checksum)
            .await
            .map_err(into_status)?;
        Ok(tonic::Response::new(proto::Empty {}))
    }

    async fn get_part_checksums(
        &self,
        request: tonic::Request<proto::GetPartChecksumsRequest>,
    ) -> Result<tonic::Response<proto::GetPartChecksumsResponse>, Status> {
        use crate::traits::S3MultipartRegistry as _;
        let request = request.into_inner();
        let id = MultipartUploadId::new(request.upload_id).map_err(into_status)?;
        if request.parts.is_empty() || request.parts.len() > MAX_CHECKSUM_BATCH_SIZE {
            return Err(into_status(Error::InvalidChecksumBatch));
        }
        let parts = request
            .parts
            .into_iter()
            .map(decode_part)
            .collect::<Result<Vec<_>, _>>()?;
        let checksums = self
            .registry
            .get_part_checksums(&id, &parts)
            .await
            .map_err(into_status)?;
        Ok(tonic::Response::new(proto::GetPartChecksumsResponse {
            checksums: checksums
                .into_iter()
                .map(|(part, checksum)| proto::PartChecksum {
                    part: Some(encode_part(part)),
                    checksum,
                })
                .collect(),
        }))
    }

    async fn remove(
        &self,
        request: tonic::Request<proto::UploadRequest>,
    ) -> Result<tonic::Response<proto::Empty>, Status> {
        use crate::traits::S3MultipartRegistry as _;
        let id = MultipartUploadId::new(request.into_inner().upload_id).map_err(into_status)?;
        self.registry.remove(&id).await.map_err(into_status)?;
        Ok(tonic::Response::new(proto::Empty {}))
    }
}

#[cfg(all(test, feature = "grpc-client"))]
mod tests {
    use super::*;

    #[test]
    fn maximum_checksum_batches_fit_the_existing_message_limit() {
        let parts: Vec<_> = (1..=10_000)
            .map(|part_number| {
                encode_part(PartReference {
                    part_number,
                    stream_id: u128::MAX,
                })
            })
            .collect();
        let request = proto::GetPartChecksumsRequest {
            upload_id: "a".repeat(32),
            parts: parts.clone(),
        };
        let response = proto::GetPartChecksumsResponse {
            checksums: parts
                .into_iter()
                .map(|part| proto::PartChecksum {
                    part: Some(part),
                    checksum: vec![255; 64],
                })
                .collect(),
        };
        assert!(request.encoded_len() < MAX_MESSAGE_SIZE);
        assert!(response.encoded_len() < MAX_MESSAGE_SIZE);
    }

    #[test]
    fn malformed_error_details_remain_rpc_errors() -> Result<(), Box<dyn std::error::Error>> {
        for status in [
            Status::with_details(Code::AlreadyExists, "duplicate", vec![0xff].into()),
            Status::with_details(
                Code::AlreadyExists,
                "duplicate",
                proto::RegistryError {
                    kind: proto::registry_error::Kind::BlobAlreadyExists as i32,
                    blob_id: vec![0; 15],
                    ..Default::default()
                }
                .encode_to_vec()
                .into(),
            ),
            Status::with_details(
                Code::NotFound,
                "wrong code",
                proto::RegistryError {
                    kind: proto::registry_error::Kind::BlobAlreadyExists as i32,
                    blob_id: 1_u128.to_be_bytes().to_vec(),
                    ..Default::default()
                }
                .encode_to_vec()
                .into(),
            ),
            Status::with_details(
                Code::NotFound,
                "invalid upload ID",
                proto::RegistryError {
                    kind: proto::registry_error::Kind::UploadNotFound as i32,
                    upload_id: "invalid".to_owned(),
                    ..Default::default()
                }
                .encode_to_vec()
                .into(),
            ),
            Status::with_details(
                Code::AlreadyExists,
                "missing conflict reference",
                proto::RegistryError {
                    kind: proto::registry_error::Kind::ChecksumConflict as i32,
                    ..Default::default()
                }
                .encode_to_vec()
                .into(),
            ),
        ] {
            if !matches!(from_status(status), Error::Rpc(_)) {
                return Err("malformed details became a typed duplicate".into());
            }
        }
        Ok(())
    }
}
