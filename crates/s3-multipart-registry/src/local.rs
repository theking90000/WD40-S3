use std::collections::BTreeMap;

use sled::{Db, Tree, transaction::Transactional};

use crate::{
    BlobId, Cursor, Error, MultipartUpload, MultipartUploadId, PageResult, PartReference,
    UploadRecord,
    traits::{
        S3MultipartRegistry, validate_checksum, validate_checksum_parts, validate_listing,
        validate_part,
    },
};

/// Clones and independent handles over the same database share atomic mappings.
#[derive(Clone)]
pub struct LocalRegistry {
    database: Db,
    uploads: Tree,
    blobs: Tree,
    checksums: Tree,
    cleanup: Tree,
}

impl LocalRegistry {
    pub fn new(database: Db) -> Result<Self, Error> {
        let registry = Self {
            uploads: database.open_tree("s3-multipart-uploads")?,
            blobs: database.open_tree("s3-multipart-blobs")?,
            checksums: database.open_tree("s3-multipart-checksums")?,
            cleanup: database.open_tree("s3-multipart-checksum-cleanup")?,
            database,
        };
        // Opening is synchronous. Resume pending cleanups before returning.
        for entry in registry.cleanup.iter() {
            let (key, _) = entry?;
            let id = std::str::from_utf8(&key)
                .ok()
                .and_then(|value| value.parse::<MultipartUploadId>().ok())
                .ok_or(Error::CorruptState("invalid checksum cleanup upload ID"))?;
            registry.purge_checksums(&id)?;
            registry.database.flush()?;
        }
        Ok(registry)
    }

    async fn flush(&self) -> Result<(), Error> {
        let database = self.database.clone();
        let (sender, receiver) = futures_channel::oneshot::channel();
        // ponytail: one thread per flush, matching the other registries to avoid sled I/O pool starvation.
        std::thread::Builder::new()
            .name("s3-multipart-registry-flush".to_owned())
            .spawn(move || {
                let result = database.flush();
                drop(database);
                let _ = sender.send(result);
            })
            .map_err(Error::FlushWorker)?;
        receiver.await??;
        Ok(())
    }

    // A collision leaves the stored state unchanged; the caller tries another ID.
    fn insert(&self, id: &MultipartUploadId, blob_id: BlobId, data: &[u8]) -> Result<bool, Error> {
        Ok((&self.uploads, &self.blobs, &self.cleanup).transaction(
            |(uploads, blobs, cleanup)| {
                let blob_key = blob_id.to_be_bytes();
                if blobs.get(blob_key)?.is_some() {
                    return Err(Error::BlobAlreadyExists(blob_id).into());
                }
                if uploads.get(id.as_str().as_bytes())?.is_some()
                    || cleanup.get(id.as_str().as_bytes())?.is_some()
                {
                    return Ok(false);
                }
                uploads.insert(id.as_str().as_bytes(), data)?;
                blobs.insert(blob_key.as_slice(), id.as_str().as_bytes())?;
                Ok(true)
            },
        )?)
    }

    fn mark_removed(&self, id: &MultipartUploadId) -> Result<(), Error> {
        let generation = self.database.generate_id()?.to_be_bytes();
        (&self.uploads, &self.blobs, &self.cleanup).transaction(|(uploads, blobs, cleanup)| {
            let key = id.as_str().as_bytes();
            let Some(data) = uploads.get(key)? else {
                return Ok(());
            };
            let upload = decode_upload(&data)?;
            let blob_key = upload.blob_id.to_be_bytes();
            let reverse = blobs
                .get(blob_key)?
                .ok_or(Error::CorruptState("missing reverse mapping"))?;
            if reverse.as_ref() != key {
                return Err(Error::CorruptState("inconsistent reverse mapping").into());
            }
            uploads.remove(key)?;
            blobs.remove(blob_key.as_slice())?;
            cleanup.insert(key, generation.as_slice())?;
            Ok(())
        })?;
        Ok(())
    }

    // Runs on the opening thread or a dedicated cleanup worker, not sled's pool.
    fn purge_checksums(&self, id: &MultipartUploadId) -> Result<(), Error> {
        let mut durable_generation = None;
        loop {
            let Some(generation) = self.cleanup.get(id.as_str().as_bytes())? else {
                return Ok(());
            };
            if durable_generation.as_ref() != Some(&generation) {
                // Another handle may have committed this marker without
                // flushing it. Never purge data before its removal is durable.
                self.database.flush()?;
                durable_generation = Some(generation.clone());
            }
            let keys = self
                .checksums
                .scan_prefix(id.as_str().as_bytes())
                .take(256)
                .map(|entry| entry.map(|(key, _)| key))
                .collect::<Result<Vec<_>, _>>()?;
            if self.purge_checksum_batch(id, &generation, &keys)? {
                return Ok(());
            }
        }
    }

    fn purge_checksum_batch(
        &self,
        id: &MultipartUploadId,
        generation: &sled::IVec,
        keys: &[sled::IVec],
    ) -> Result<bool, Error> {
        Ok((&self.uploads, &self.checksums, &self.cleanup).transaction(
            |(uploads, checksums, cleanup)| {
                let key = id.as_str().as_bytes();
                let marker = cleanup.get(key)?;
                if marker.is_none() {
                    return Ok(true);
                }
                // An ID may have been reused and removed again since the scan.
                // Start a new scan instead of purging a different generation.
                if marker.as_ref() != Some(generation) {
                    return Ok(false);
                }
                if uploads.get(key)?.is_some() {
                    return Err(Error::CorruptState(
                        "checksum cleanup references an active upload",
                    )
                    .into());
                }
                for key in keys {
                    checksums.remove(key.as_ref())?;
                }
                if keys.len() < 256 {
                    cleanup.remove(key)?;
                    return Ok(true);
                }
                Ok(false)
            },
        )?)
    }
}

fn checksum_key(id: &MultipartUploadId, part: PartReference) -> [u8; 50] {
    let mut key = [0_u8; 50];
    key[..32].copy_from_slice(id.as_str().as_bytes());
    key[32..34].copy_from_slice(&part.part_number.to_be_bytes());
    key[34..].copy_from_slice(&part.stream_id.to_be_bytes());
    key
}

fn decode_upload(data: &[u8]) -> Result<MultipartUpload, Error> {
    let (upload, tail) = postcard::take_from_bytes(data)?;
    if !tail.is_empty() {
        return Err(Error::CorruptState("trailing serialized bytes"));
    }
    Ok(upload)
}

impl S3MultipartRegistry for LocalRegistry {
    async fn create(&self, upload: MultipartUpload) -> Result<MultipartUploadId, Error> {
        let data = postcard::to_allocvec(&upload)?;
        loop {
            let mut random = [0_u8; 16];
            getrandom::fill(&mut random)?;
            let id = MultipartUploadId::new(format!("{:032x}", u128::from_be_bytes(random)))?;
            if self.insert(&id, upload.blob_id, &data)? {
                self.flush().await?;
                return Ok(id);
            }
        }
    }

    async fn get(&self, id: &MultipartUploadId) -> Result<Option<MultipartUpload>, Error> {
        self.uploads
            .get(id.as_str().as_bytes())?
            .map(|data| decode_upload(&data))
            .transpose()
    }

    async fn save_part_checksum(
        &self,
        id: &MultipartUploadId,
        part: PartReference,
        checksum: Vec<u8>,
    ) -> Result<(), Error> {
        validate_part(&part)?;
        validate_checksum(&checksum)?;
        let key = checksum_key(id, part);
        (&self.uploads, &self.checksums).transaction(|(uploads, checksums)| {
            if uploads.get(id.as_str().as_bytes())?.is_none() {
                return Err(Error::UploadNotFound(id.clone()).into());
            }
            if let Some(stored) = checksums.get(key)? {
                if stored.as_ref() != checksum.as_slice() {
                    return Err(Error::ChecksumConflict(part).into());
                }
            } else {
                checksums.insert(key.as_slice(), checksum.as_slice())?;
            }
            Ok(())
        })?;
        self.flush().await
    }

    async fn get_part_checksums(
        &self,
        id: &MultipartUploadId,
        parts: &[PartReference],
    ) -> Result<BTreeMap<PartReference, Vec<u8>>, Error> {
        validate_checksum_parts(parts)?;
        Ok(
            (&self.uploads, &self.checksums).transaction(|(uploads, checksums)| {
                if uploads.get(id.as_str().as_bytes())?.is_none() {
                    return Err(Error::UploadNotFound(id.clone()).into());
                }
                let mut result = BTreeMap::new();
                for &part in parts {
                    if let Some(checksum) = checksums.get(checksum_key(id, part))? {
                        validate_checksum(&checksum)
                            .map_err(|_| Error::CorruptState("invalid stored checksum length"))?;
                        result.insert(part, checksum.to_vec());
                    }
                }
                Ok(result)
            })?,
        )
    }

    async fn list(
        &self,
        bucket: &str,
        prefix: &str,
        cursor: Option<&Cursor>,
        limit: Option<usize>,
    ) -> Result<PageResult, Error> {
        let limit = validate_listing(bucket, prefix, cursor, limit)?;
        let retained_limit = limit.checked_add(1).ok_or(Error::InvalidLimit)?;
        let mut selected = BTreeMap::new();

        // Sessions are indexed by random ID. Scan them all but retain only the
        // first page and one lookahead entry in key/ID order. No index is added.
        for entry in self.uploads.iter() {
            let (stored_id, data) = entry?;
            let upload = decode_upload(&data)?;
            if upload.bucket != bucket || !upload.key.starts_with(prefix) {
                continue;
            }
            let id = std::str::from_utf8(&stored_id)
                .map_err(|_| Error::CorruptState("invalid stored upload ID"))?
                .parse::<MultipartUploadId>()
                .map_err(|_| Error::CorruptState("invalid stored upload ID"))?;
            if cursor.is_some_and(|cursor| {
                upload.key < cursor.key
                    || (upload.key == cursor.key
                        && cursor.upload_id.as_ref().is_none_or(|after| id <= *after))
            }) {
                continue;
            }
            selected.insert((upload.key.clone(), id), upload);
            if selected.len() > retained_limit {
                let _ = selected.pop_last();
            }
        }

        let has_more = selected.len() > limit;
        if has_more {
            let _ = selected.pop_last();
        }
        let records: Vec<_> = selected
            .into_iter()
            .map(|((_, upload_id), upload)| UploadRecord { upload_id, upload })
            .collect();
        let next_cursor = if has_more {
            let last = records
                .last()
                .ok_or(Error::CorruptState("empty listing page"))?;
            Some(Cursor {
                bucket: bucket.to_owned(),
                prefix: prefix.to_owned(),
                key: last.upload.key.clone(),
                upload_id: Some(last.upload_id.clone()),
            })
        } else {
            None
        };
        Ok(PageResult {
            records,
            next_cursor,
        })
    }

    async fn remove(&self, id: &MultipartUploadId) -> Result<(), Error> {
        let registry = self.clone();
        let id = id.clone();
        let (sender, receiver) = futures_channel::oneshot::channel();
        std::thread::Builder::new()
            .name("s3-multipart-registry-cleanup".to_owned())
            .spawn(move || {
                let result = (|| {
                    registry.mark_removed(&id)?;
                    registry.purge_checksums(&id)?;
                    registry.database.flush()?;
                    Ok::<_, Error>(())
                })();
                drop(registry);
                let _ = sender.send(result);
            })
            .map_err(Error::FlushWorker)?;
        receiver.await??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reopening_resumes_partially_purged_checksums_and_preserves_other_sessions()
    -> Result<(), Box<dyn std::error::Error>> {
        futures_executor::block_on(async {
            let unique = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_nanos();
            let path = std::env::temp_dir().join(format!(
                "wd40-checksum-recovery-{}-{unique}",
                std::process::id()
            ));
            let result = async {
                let (removed, active) = {
                    let registry = LocalRegistry::new(sled::open(&path)?)?;
                    let upload = MultipartUpload {
                        blob_id: 1,
                        bucket: "bucket".to_owned(),
                        key: "key".to_owned(),
                        metadata: BTreeMap::new(),
                    };
                    let removed = registry.create(upload.clone()).await?;
                    let active = registry
                        .create(MultipartUpload {
                            blob_id: 2,
                            ..upload
                        })
                        .await?;
                    let reference = PartReference {
                        part_number: 1,
                        stream_id: 1,
                    };
                    registry
                        .save_part_checksum(&active, reference, vec![7; 32])
                        .await?;
                    for stream_id in 0..600 {
                        registry.checksums.insert(
                            checksum_key(
                                &removed,
                                PartReference {
                                    stream_id,
                                    ..reference
                                },
                            )
                            .as_slice(),
                            &[1_u8; 32],
                        )?;
                    }
                    registry.mark_removed(&removed)?;
                    registry.database.flush()?;
                    // Simulate an interruption after deleting one cleanup batch.
                    let mut batch = sled::Batch::default();
                    for entry in registry
                        .checksums
                        .scan_prefix(removed.as_str().as_bytes())
                        .take(256)
                    {
                        batch.remove(entry?.0);
                    }
                    registry.checksums.apply_batch(batch)?;
                    registry.database.flush()?;
                    (removed, active)
                };
                let registry = LocalRegistry::new(sled::open(&path)?)?;
                assert!(registry.get(&removed).await?.is_none());
                assert!(registry.cleanup.is_empty());
                assert_eq!(registry.checksums.len(), 1);
                let reference = PartReference {
                    part_number: 1,
                    stream_id: 1,
                };
                assert_eq!(
                    registry.get_part_checksums(&active, &[reference]).await?,
                    BTreeMap::from([(reference, vec![7; 32])])
                );
                assert!(matches!(
                    registry
                        .save_part_checksum(&removed, reference, vec![1])
                        .await,
                    Err(Error::UploadNotFound(_))
                ));
                Ok::<_, Box<dyn std::error::Error>>(())
            }
            .await;
            std::fs::remove_dir_all(path)?;
            result
        })
    }

    #[test]
    fn pending_cleanup_reserves_its_id_and_corrupt_checksums_are_rejected()
    -> Result<(), Box<dyn std::error::Error>> {
        futures_executor::block_on(async {
            let registry = LocalRegistry::new(sled::Config::new().temporary(true).open()?)?;
            let upload = MultipartUpload {
                blob_id: 1,
                bucket: "bucket".to_owned(),
                key: "key".to_owned(),
                metadata: BTreeMap::new(),
            };
            let id = registry.create(upload.clone()).await?;
            let part = PartReference {
                part_number: 1,
                stream_id: 1,
            };
            registry
                .checksums
                .insert(checksum_key(&id, part).as_slice(), &[1_u8; 65][..])?;
            assert!(matches!(
                registry.get_part_checksums(&id, &[part]).await,
                Err(Error::CorruptState(_))
            ));
            registry.mark_removed(&id)?;
            let old_generation = registry.cleanup.get(id.as_str().as_bytes())?.unwrap();
            assert!(!registry.insert(&id, 1, &postcard::to_allocvec(&upload)?)?);
            registry.flush().await?;
            registry.purge_checksums(&id)?;
            registry.flush().await?;
            assert!(registry.insert(&id, 1, &postcard::to_allocvec(&upload)?)?);
            // A stale cleanup worker must leave the reused session untouched.
            registry.save_part_checksum(&id, part, vec![2]).await?;
            registry.purge_checksums(&id)?;
            assert_eq!(
                registry.get_part_checksums(&id, &[part]).await?,
                BTreeMap::from([(part, vec![2])])
            );
            registry.mark_removed(&id)?;
            // An old, empty scan must not remove a new generation's marker.
            assert!(!registry.purge_checksum_batch(&id, &old_generation, &[])?);
            assert!(registry.cleanup.contains_key(id.as_str().as_bytes())?);
            assert_eq!(registry.checksums.len(), 1);
            registry.purge_checksums(&id)?;
            registry.database.flush()?;
            assert!(registry.checksums.is_empty());
            assert!(registry.cleanup.is_empty());
            Ok(())
        })
    }

    #[test]
    fn sessions_from_the_original_postcard_layout_remain_readable()
    -> Result<(), Box<dyn std::error::Error>> {
        futures_executor::block_on(async {
            let database = sled::Config::new().temporary(true).open()?;
            let id = MultipartUploadId::new("a".repeat(32))?;
            let metadata = BTreeMap::from([("custom".to_owned(), "value".to_owned())]);
            // Postcard encodes the old four-field struct in field order.
            let data = postcard::to_allocvec(&(7_u128, "bucket", "key", &metadata))?;
            database
                .open_tree("s3-multipart-uploads")?
                .insert(id.as_str().as_bytes(), data)?;
            database
                .open_tree("s3-multipart-blobs")?
                .insert(7_u128.to_be_bytes(), id.as_str().as_bytes())?;
            let registry = LocalRegistry::new(database)?;
            assert_eq!(
                registry.get(&id).await?,
                Some(MultipartUpload {
                    blob_id: 7,
                    bucket: "bucket".to_owned(),
                    key: "key".to_owned(),
                    metadata,
                })
            );
            assert!(
                registry
                    .get_part_checksums(
                        &id,
                        &[PartReference {
                            part_number: 1,
                            stream_id: 1
                        }]
                    )
                    .await?
                    .is_empty()
            );
            registry.remove(&id).await?;
            Ok(())
        })
    }

    #[test]
    fn listing_resumes_by_key_and_id_after_removal() -> Result<(), Box<dyn std::error::Error>> {
        futures_executor::block_on(async {
            let database = sled::Config::new().temporary(true).open()?;
            let registry = LocalRegistry::new(database)?;
            for (blob_id, bucket, key, id) in [
                (1_u128, "bucket", "p/b", 1_u128),
                (2, "bucket", "p/a", 3),
                (3, "bucket", "p/a", 2),
                (4, "other", "p/a", 4),
                (5, "bucket", "else", 5),
            ] {
                let id = MultipartUploadId::new(format!("{id:032x}"))?;
                let upload = MultipartUpload {
                    blob_id,
                    bucket: bucket.to_owned(),
                    key: key.to_owned(),
                    metadata: BTreeMap::from([("custom".to_owned(), "value".to_owned())]),
                };
                if !registry.insert(&id, blob_id, &postcard::to_allocvec(&upload)?)? {
                    return Err("fixture ID collided".into());
                }
            }
            let first = registry.list("bucket", "p/", None, Some(1)).await?;
            let record = first.records.first().ok_or("missing first record")?;
            if first.records.len() != 1
                || record.upload.key != "p/a"
                || record.upload_id.as_str() != format!("{:032x}", 2_u128)
                || record.upload.metadata.get("custom").map(String::as_str) != Some("value")
            {
                return Err("listing changed order, scope or metadata".into());
            }
            let cursor = first.next_cursor.ok_or("missing first cursor")?;
            let cursor: Cursor = postcard::from_bytes(&postcard::to_allocvec(&cursor)?)?;
            registry
                .remove(
                    cursor
                        .upload_id
                        .as_ref()
                        .ok_or("missing cursor upload ID")?,
                )
                .await?;
            let second = registry
                .list("bucket", "p/", Some(&cursor), Some(1))
                .await?;
            let record = second.records.first().ok_or("missing second record")?;
            if second.records.len() != 1
                || record.upload.key != "p/a"
                || record.upload_id.as_str() != format!("{:032x}", 3_u128)
            {
                return Err("removed marker skipped another upload for its key".into());
            }
            let cursor = second.next_cursor.ok_or("missing second cursor")?;
            let last = registry
                .list("bucket", "p/", Some(&cursor), Some(1))
                .await?;
            if last.records.len() != 1
                || last
                    .records
                    .first()
                    .map(|record| record.upload.key.as_str())
                    != Some("p/b")
                || last.next_cursor.is_some()
            {
                return Err("full final page was truncated".into());
            }
            let key_only = Cursor {
                upload_id: None,
                ..cursor
            };
            let after_key = registry
                .list("bucket", "p/", Some(&key_only), Some(1))
                .await?;
            if after_key != last {
                return Err("key-only cursor did not skip every upload for the key".into());
            }
            if !matches!(
                registry
                    .list("bucket", "other/", Some(&key_only), Some(1))
                    .await,
                Err(Error::InvalidCursor)
            ) {
                return Err("cursor accepted a different prefix".into());
            }
            for limit in [0, 1_001] {
                if !matches!(
                    registry.list("bucket", "", None, Some(limit)).await,
                    Err(Error::InvalidLimit)
                ) {
                    return Err("invalid page limit accepted".into());
                }
            }
            let empty = registry.list("absent", "", None, None).await?;
            if !empty.records.is_empty() || empty.next_cursor.is_some() {
                return Err("empty bucket returned a page".into());
            }
            Ok(())
        })
    }

    #[test]
    fn collision_preserves_both_mappings() -> Result<(), Box<dyn std::error::Error>> {
        let database = sled::Config::new().temporary(true).open()?;
        let registry = LocalRegistry::new(database)?;
        let id = MultipartUploadId::new("a".repeat(32))?;
        let first = MultipartUpload {
            blob_id: 1,
            bucket: String::new(),
            key: String::new(),
            metadata: Default::default(),
        };
        let second = MultipartUpload {
            blob_id: 2,
            ..first.clone()
        };
        let first_data = postcard::to_allocvec(&first)?;
        if !registry.insert(&id, 1, &first_data)? {
            return Err("first insertion collided".into());
        }
        if registry.insert(&id, 2, &postcard::to_allocvec(&second)?)?
            || registry.blobs.get(2_u128.to_be_bytes())?.is_some()
            || registry.uploads.get(id.as_str().as_bytes())?.as_deref()
                != Some(first_data.as_slice())
        {
            return Err("collision changed registry state".into());
        }
        Ok(())
    }
}
