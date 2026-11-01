//! Connected gRPC client. Failed operations are not replayed.
use std::collections::{BTreeMap, BTreeSet};

use tonic::{Status, transport::Endpoint};

use crate::{
    Cursor, Error, MultipartUpload, MultipartUploadId, PageResult, PartReference, UploadRecord,
    grpc::{self, proto},
    traits::{
        S3MultipartRegistry, validate_checksum, validate_checksum_parts, validate_listing,
        validate_part,
    },
};

/// Clones share an HTTP/2 channel without an application mutex.
#[derive(Clone)]
pub struct RemoteRegistry {
    client:
        proto::s3_multipart_registry_client::S3MultipartRegistryClient<tonic::transport::Channel>,
}

impl RemoteRegistry {
    /// Requires a Tokio runtime. TLS configuration belongs to the caller's endpoint.
    pub async fn connect(endpoint: Endpoint) -> Result<Self, Error> {
        match endpoint.uri().scheme_str() {
            Some("http") => {}
            Some("https") => {
                #[cfg(not(feature = "grpc-tls"))]
                return Err(Error::Rpc(Status::invalid_argument(
                    "HTTPS requires grpc-tls",
                )));
            }
            _ => {
                return Err(Error::Rpc(Status::invalid_argument(
                    "registry endpoint requires http or https",
                )));
            }
        }
        let channel = endpoint.connect().await.map_err(Error::Transport)?;
        Ok(Self {
            client: proto::s3_multipart_registry_client::S3MultipartRegistryClient::new(channel)
                .max_decoding_message_size(grpc::MAX_MESSAGE_SIZE)
                .max_encoding_message_size(grpc::MAX_MESSAGE_SIZE),
        })
    }
}

impl S3MultipartRegistry for RemoteRegistry {
    async fn create(&self, upload: MultipartUpload) -> Result<MultipartUploadId, Error> {
        let response = self
            .client
            .clone()
            .create(proto::CreateRequest {
                upload: Some(grpc::encode_upload(upload)),
            })
            .await
            .map_err(grpc::from_status)?
            .into_inner();
        MultipartUploadId::new(response.upload_id)
            .map_err(|_| Error::Rpc(Status::data_loss("invalid upload ID")))
    }

    async fn get(&self, id: &MultipartUploadId) -> Result<Option<MultipartUpload>, Error> {
        let response = self
            .client
            .clone()
            .get(proto::UploadRequest {
                upload_id: id.as_str().to_owned(),
            })
            .await
            .map_err(grpc::from_status)?
            .into_inner();
        response
            .upload
            .map(grpc::decode_upload)
            .transpose()
            .map_err(|error| Error::Rpc(Status::data_loss(error.message())))
    }

    async fn list(
        &self,
        bucket: &str,
        prefix: &str,
        cursor: Option<&Cursor>,
        limit: Option<usize>,
    ) -> Result<PageResult, Error> {
        let limit = validate_listing(bucket, prefix, cursor, limit)?;
        let response = self
            .client
            .clone()
            .list(proto::ListRequest {
                bucket: bucket.to_owned(),
                prefix: prefix.to_owned(),
                cursor: cursor.cloned().map(grpc::encode_cursor),
                limit: Some(u32::try_from(limit).map_err(|_| Error::InvalidLimit)?),
            })
            .await
            .map_err(grpc::from_status)?
            .into_inner();
        let records = response
            .records
            .into_iter()
            .map(|record| {
                let upload_id = MultipartUploadId::new(record.upload_id)
                    .map_err(|_| Error::Rpc(Status::data_loss("invalid upload ID")))?;
                let upload = record
                    .upload
                    .ok_or_else(|| Error::Rpc(Status::data_loss("missing listed upload")))?;
                let upload = grpc::decode_upload(upload)
                    .map_err(|error| Error::Rpc(Status::data_loss(error.message())))?;
                Ok(UploadRecord { upload_id, upload })
            })
            .collect::<Result<Vec<_>, Error>>()?;
        let next_cursor = response
            .next_cursor
            .map(grpc::decode_cursor)
            .transpose()
            .map_err(|error| Error::Rpc(Status::data_loss(error.to_string())))?;
        validate_listing(bucket, prefix, next_cursor.as_ref(), Some(limit))
            .map_err(|error| Error::Rpc(Status::data_loss(error.to_string())))?;
        Ok(PageResult {
            records,
            next_cursor,
        })
    }

    async fn save_part_checksum(
        &self,
        id: &MultipartUploadId,
        part: PartReference,
        checksum: Vec<u8>,
    ) -> Result<(), Error> {
        validate_part(&part)?;
        validate_checksum(&checksum)?;
        self.client
            .clone()
            .save_part_checksum(proto::SavePartChecksumRequest {
                upload_id: id.as_str().to_owned(),
                part: Some(grpc::encode_part(part)),
                checksum,
            })
            .await
            .map_err(grpc::from_status)?;
        Ok(())
    }

    async fn get_part_checksums(
        &self,
        id: &MultipartUploadId,
        parts: &[PartReference],
    ) -> Result<BTreeMap<PartReference, Vec<u8>>, Error> {
        let requested = validate_checksum_parts(parts)?;
        let response = self
            .client
            .clone()
            .get_part_checksums(proto::GetPartChecksumsRequest {
                upload_id: id.as_str().to_owned(),
                parts: parts.iter().copied().map(grpc::encode_part).collect(),
            })
            .await
            .map_err(grpc::from_status)?
            .into_inner();
        decode_checksums(&requested, response)
    }

    async fn remove(&self, id: &MultipartUploadId) -> Result<(), Error> {
        self.client
            .clone()
            .remove(proto::UploadRequest {
                upload_id: id.as_str().to_owned(),
            })
            .await
            .map_err(grpc::from_status)?;
        Ok(())
    }
}

fn decode_checksums(
    requested: &BTreeSet<PartReference>,
    response: proto::GetPartChecksumsResponse,
) -> Result<BTreeMap<PartReference, Vec<u8>>, Error> {
    if response.checksums.len() > requested.len() {
        return Err(Error::Rpc(Status::data_loss("too many checksums returned")));
    }
    let mut result = BTreeMap::new();
    for record in response.checksums {
        let part = record
            .part
            .ok_or_else(|| Error::Rpc(Status::data_loss("missing checksum reference")))?;
        let part = grpc::decode_part(part)
            .map_err(|error| Error::Rpc(Status::data_loss(error.message())))?;
        validate_checksum(&record.checksum)
            .map_err(|error| Error::Rpc(Status::data_loss(error.to_string())))?;
        if !requested.contains(&part) || result.insert(part, record.checksum).is_some() {
            return Err(Error::Rpc(Status::data_loss(
                "unexpected or duplicate checksum reference",
            )));
        }
    }
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    #[test]
    fn malformed_checksum_responses_are_data_loss_errors() {
        let first = PartReference {
            part_number: 1,
            stream_id: 1,
        };
        let second = PartReference {
            part_number: 2,
            stream_id: 2,
        };
        let requested = BTreeSet::from([first, second]);
        let valid = proto::PartChecksum {
            part: Some(grpc::encode_part(first)),
            checksum: vec![1; 32],
        };
        for checksums in [
            vec![proto::PartChecksum {
                part: None,
                ..valid.clone()
            }],
            vec![proto::PartChecksum {
                part: Some(proto::PartReference {
                    part_number: 0,
                    stream_id: vec![0; 16],
                }),
                ..valid.clone()
            }],
            vec![proto::PartChecksum {
                part: Some(proto::PartReference {
                    part_number: 1,
                    stream_id: vec![0; 15],
                }),
                ..valid.clone()
            }],
            vec![proto::PartChecksum {
                checksum: vec![],
                ..valid.clone()
            }],
            vec![proto::PartChecksum {
                checksum: vec![1; 65],
                ..valid.clone()
            }],
            vec![proto::PartChecksum {
                part: Some(grpc::encode_part(PartReference {
                    part_number: 3,
                    stream_id: 3,
                })),
                ..valid.clone()
            }],
            vec![valid.clone(), valid.clone()],
            vec![valid.clone(); 3],
        ] {
            assert!(
                matches!(decode_checksums(&requested, proto::GetPartChecksumsResponse { checksums }),
                Err(Error::Rpc(status)) if status.code() == Code::DataLoss)
            );
        }
        assert_eq!(
            decode_checksums(
                &requested,
                proto::GetPartChecksumsResponse {
                    checksums: vec![valid]
                }
            )
            .unwrap(),
            BTreeMap::from([(first, vec![1; 32])])
        );
        assert!(
            decode_checksums(
                &requested,
                proto::GetPartChecksumsResponse { checksums: vec![] }
            )
            .unwrap()
            .is_empty()
        );
    }
}
