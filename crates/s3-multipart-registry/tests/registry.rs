use std::{
    collections::BTreeMap,
    sync::{Arc, Barrier},
    time::{SystemTime, UNIX_EPOCH},
};

use futures_executor::block_on;
use s3_multipart_registry::{
    Error, LocalRegistry, MultipartUpload, MultipartUploadId, S3MultipartRegistry,
    traits::S3MultipartRegistry as _,
};

type TestResult = Result<(), Box<dyn std::error::Error + Send + Sync>>;

fn check(condition: bool, message: &'static str) -> TestResult {
    if condition {
        Ok(())
    } else {
        Err(message.into())
    }
}

fn database() -> Result<sled::Db, sled::Error> {
    sled::Config::new()
        .temporary(true)
        .flush_every_ms(None)
        .open()
}

fn upload(blob_id: u128) -> MultipartUpload {
    MultipartUpload {
        blob_id,
        bucket: "bucket".to_owned(),
        key: "directory/密.txt".to_owned(),
        metadata: BTreeMap::from([
            ("content-type".to_owned(), "text/plain".to_owned()),
            ("custom".to_owned(), "valeur 密".to_owned()),
        ]),
    }
}

#[test]
fn ids_and_metadata_round_trip() -> TestResult {
    let value = "0123456789abcdef0123456789abcdef".to_owned();
    let id = MultipartUploadId::new(value.clone())?;
    check(
        MultipartUploadId::try_from(value.clone())? == id,
        "TryFrom changed ID",
    )?;
    check(
        value.parse::<MultipartUploadId>()? == id,
        "FromStr changed ID",
    )?;
    let decoded: MultipartUploadId = postcard::from_bytes(&postcard::to_allocvec(&id)?)?;
    check(decoded == id, "ID serialization changed value")?;
    for invalid in [
        String::new(),
        "a".repeat(31),
        "a".repeat(33),
        "A".repeat(32),
        "g".repeat(32),
        "密".repeat(32),
    ] {
        check(
            matches!(
                MultipartUploadId::new(invalid.clone()),
                Err(Error::InvalidUploadId)
            ),
            "invalid ID accepted",
        )?;
        check(
            postcard::from_bytes::<MultipartUploadId>(&postcard::to_allocvec(&invalid)?).is_err(),
            "deserialization accepted invalid ID",
        )?;
    }
    let original = upload(u128::MAX);
    let decoded: MultipartUpload = postcard::from_bytes(&postcard::to_allocvec(&original)?)?;
    check(decoded == original, "metadata serialization changed upload")
}

#[test]
fn create_get_remove_and_blob_reuse() -> TestResult {
    block_on(async {
        let registry = S3MultipartRegistry::Local(LocalRegistry::new(database()?)?);
        let absent = MultipartUploadId::new("0".repeat(32))?;
        check(
            registry.get(&absent).await?.is_none(),
            "absent upload returned",
        )?;
        registry.remove(&absent).await?;
        let original = upload(u128::MAX);
        let id = registry.create(original.clone()).await?;
        check(
            registry.get(&id).await? == Some(original.clone()),
            "upload changed",
        )?;
        for duplicate in [
            original.clone(),
            MultipartUpload {
                key: "other".to_owned(),
                ..original.clone()
            },
        ] {
            check(
                matches!(registry.create(duplicate).await, Err(Error::BlobAlreadyExists(value)) if value == u128::MAX),
                "duplicate blob accepted",
            )?;
        }
        check(
            registry.get(&id).await? == Some(original.clone()),
            "duplicate changed upload",
        )?;
        registry.remove(&id).await?;
        registry.remove(&id).await?;
        check(
            registry.get(&id).await?.is_none(),
            "removed upload returned",
        )?;
        let next = registry.create(original.clone()).await?;
        check(
            registry.get(&next).await? == Some(original),
            "blob reuse failed",
        )
    })
}

#[test]
fn concurrent_creates_preserve_bijection() -> TestResult {
    let database = database()?;
    let barrier = Arc::new(Barrier::new(2));
    let mut workers = Vec::new();
    for _ in 0..2 {
        let registry = LocalRegistry::new(database.clone())?;
        let barrier = barrier.clone();
        workers.push(std::thread::Builder::new().spawn(move || {
            barrier.wait();
            block_on(registry.create(upload(42)))
        })?);
    }
    let mut winner = None;
    let mut duplicate = false;
    for worker in workers {
        match worker.join().map_err(|_| "creation worker panicked")? {
            Ok(id) => {
                check(winner.is_none(), "two creates succeeded for the same blob")?;
                winner = Some(id);
            }
            Err(Error::BlobAlreadyExists(42)) => {
                check(!duplicate, "both creates failed as duplicates")?;
                duplicate = true;
            }
            Err(error) => return Err(error.into()),
        }
    }
    check(duplicate, "missing typed duplicate")?;
    let id = winner.ok_or("no successful create")?;
    check(
        database.open_tree("s3-multipart-uploads")?.len() == 1,
        "extra upload persisted",
    )?;
    let blobs = database.open_tree("s3-multipart-blobs")?;
    check(blobs.len() == 1, "extra reverse mapping persisted")?;
    check(
        blobs.get(42_u128.to_be_bytes())?.as_deref() == Some(id.as_str().as_bytes()),
        "reverse mapping changed",
    )
}

#[test]
fn reopening_preserves_creation_and_removal() -> TestResult {
    let unique = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
    let path = std::env::temp_dir().join(format!("wd40-multipart-{}-{unique}", std::process::id()));
    let result = block_on(async {
        let original = upload(7);
        let id = {
            let registry = LocalRegistry::new(sled::open(&path)?)?;
            registry.create(original.clone()).await?
        };
        {
            let registry = LocalRegistry::new(sled::open(&path)?)?;
            check(
                registry.get(&id).await? == Some(original.clone()),
                "reopen lost upload",
            )?;
            registry.remove(&id).await?;
        }
        let registry = LocalRegistry::new(sled::open(&path)?)?;
        check(
            registry.get(&id).await?.is_none(),
            "reopen restored removed upload",
        )?;
        registry.create(original).await?;
        Ok(())
    });
    std::fs::remove_dir_all(path)?;
    result
}

#[test]
fn corrupted_metadata_and_reverse_mapping_are_reported() -> TestResult {
    block_on(async {
        let database = database()?;
        let registry = LocalRegistry::new(database.clone())?;
        let id = registry.create(upload(8)).await?;
        let uploads = database.open_tree("s3-multipart-uploads")?;
        let original = uploads
            .get(id.as_str().as_bytes())?
            .ok_or("missing upload")?;
        let mut corrupt = original.to_vec();
        corrupt.push(0);
        uploads.insert(id.as_str().as_bytes(), corrupt)?;
        check(
            matches!(registry.get(&id).await, Err(Error::CorruptState(_))),
            "trailing bytes accepted",
        )?;
        uploads.insert(id.as_str().as_bytes(), original)?;
        database
            .open_tree("s3-multipart-blobs")?
            .remove(8_u128.to_be_bytes())?;
        check(
            matches!(registry.remove(&id).await, Err(Error::CorruptState(_))),
            "missing reverse mapping ignored",
        )?;
        check(
            registry.get(&id).await? == Some(upload(8)),
            "failed removal changed session",
        )
    })
}

fn part(part_number: u16, stream_id: u128) -> s3_multipart_registry::PartReference {
    s3_multipart_registry::PartReference {
        part_number,
        stream_id,
    }
}

#[test]
fn checksums_keep_stream_versions_and_reject_conflicting_retries() -> TestResult {
    block_on(async {
        let database = database()?;
        let registry = LocalRegistry::new(database.clone())?;
        let id = registry.create(upload(40)).await?;
        let other = registry.create(upload(41)).await?;
        let first = part(1, 10);
        let replacement = part(1, u128::MAX);
        let missing = part(2, 10);
        registry.save_part_checksum(&id, first, vec![1; 32]).await?;
        registry.save_part_checksum(&id, first, vec![1; 32]).await?;
        registry
            .save_part_checksum(&id, replacement, vec![2; 32])
            .await?;
        registry
            .save_part_checksum(&other, first, vec![3; 32])
            .await?;
        check(
            matches!(registry.save_part_checksum(&id, first, vec![9; 32]).await,
            Err(Error::ChecksumConflict(value)) if value == first),
            "conflicting retry accepted",
        )?;
        check(
            registry
                .get_part_checksums(&id, &[first, replacement, missing])
                .await?
                == BTreeMap::from([(first, vec![1; 32]), (replacement, vec![2; 32])]),
            "wrong stream checksum returned",
        )?;
        registry.remove(&id).await?;
        registry.remove(&id).await?;
        check(
            matches!(registry.get_part_checksums(&id, &[first]).await,
            Err(Error::UploadNotFound(value)) if value == id),
            "removed session checksums returned",
        )?;
        check(
            matches!(registry.save_part_checksum(&id, first, vec![1]).await,
            Err(Error::UploadNotFound(value)) if value == id),
            "late checksum insertion succeeded",
        )?;
        check(
            registry.get_part_checksums(&other, &[first]).await?
                == BTreeMap::from([(first, vec![3; 32])]),
            "removal changed another session",
        )?;
        check(
            database
                .open_tree("s3-multipart-checksum-cleanup")?
                .is_empty(),
            "cleanup marker remained",
        )?;
        check(
            database.open_tree("s3-multipart-checksums")?.len() == 1,
            "removed checksums remained",
        )
    })
}

#[test]
fn checksum_input_bounds_and_missing_records_are_explicit() -> TestResult {
    block_on(async {
        let registry = LocalRegistry::new(database()?)?;
        let id = registry.create(upload(50)).await?;
        for number in [0, 10_001, u16::MAX] {
            check(
                matches!(
                    registry
                        .save_part_checksum(&id, part(number, 1), vec![1])
                        .await,
                    Err(Error::InvalidPartNumber)
                ),
                "invalid part number accepted",
            )?;
        }
        for checksum in [vec![], vec![0; 65]] {
            check(
                matches!(
                    registry.save_part_checksum(&id, part(1, 1), checksum).await,
                    Err(Error::InvalidChecksum)
                ),
                "invalid checksum accepted",
            )?;
        }
        for parts in [vec![], vec![part(1, 1); 2], vec![part(1, 1); 10_001]] {
            check(
                matches!(
                    registry.get_part_checksums(&id, &parts).await,
                    Err(Error::InvalidChecksumBatch)
                ),
                "invalid checksum batch accepted",
            )?;
        }
        check(
            matches!(
                registry.get_part_checksums(&id, &[part(0, 1)]).await,
                Err(Error::InvalidPartNumber)
            ),
            "invalid lookup part accepted",
        )?;
        let parts: Vec<_> = (1..=10_000).map(|number| part(number, 1)).collect();
        check(
            registry.get_part_checksums(&id, &parts).await?.is_empty(),
            "missing checksum invented",
        )?;
        for (reference, checksum) in [
            (part(1, 1), vec![0]),
            (part(10_000, u128::MAX), vec![255; 64]),
        ] {
            registry
                .save_part_checksum(&id, reference, checksum.clone())
                .await?;
            check(
                registry
                    .get_part_checksums(&id, &[reference])
                    .await?
                    .get(&reference)
                    == Some(&checksum),
                "checksum boundary changed",
            )?;
        }
        Ok(())
    })
}

#[test]
fn concurrent_checksum_writes_preserve_parts_and_report_one_conflict() -> TestResult {
    let database = database()?;
    let registry = LocalRegistry::new(database.clone())?;
    let id = block_on(registry.create(upload(60)))?;
    let barrier = Arc::new(Barrier::new(4));
    let mut workers = Vec::new();
    for (reference, checksum) in [
        (part(1, 1), vec![1]),
        (part(1, 1), vec![2]),
        (part(1, 2), vec![3]),
        (part(2, 3), vec![4]),
    ] {
        let registry = LocalRegistry::new(database.clone())?;
        let id = id.clone();
        let barrier = barrier.clone();
        workers.push(std::thread::spawn(move || {
            barrier.wait();
            block_on(registry.save_part_checksum(&id, reference, checksum))
        }));
    }
    let mut conflicts = 0;
    for worker in workers {
        match worker.join().map_err(|_| "checksum worker panicked")? {
            Ok(()) => {}
            Err(Error::ChecksumConflict(value)) if value == part(1, 1) => conflicts += 1,
            Err(error) => return Err(error.into()),
        }
    }
    check(
        conflicts == 1,
        "concurrent conflicting writes did not have one winner",
    )?;
    let checksums =
        block_on(registry.get_part_checksums(&id, &[part(1, 1), part(1, 2), part(2, 3)]))?;
    check(
        checksums.len() == 3
            && checksums.get(&part(1, 2)) == Some(&vec![3])
            && checksums.get(&part(2, 3)) == Some(&vec![4]),
        "concurrent write lost another part",
    )
}

#[test]
fn concurrent_removal_never_leaves_late_checksums() -> TestResult {
    let database = database()?;
    let registry = LocalRegistry::new(database.clone())?;
    for iteration in 0..16 {
        let id = block_on(registry.create(upload(100 + iteration)))?;
        let barrier = Arc::new(Barrier::new(3));
        let writer = LocalRegistry::new(database.clone())?;
        let remover = LocalRegistry::new(database.clone())?;
        let second_remover = LocalRegistry::new(database.clone())?;
        let write_id = id.clone();
        let write_barrier = barrier.clone();
        let writer = std::thread::spawn(move || {
            write_barrier.wait();
            block_on(writer.save_part_checksum(&write_id, part(1, 1), vec![1; 32]))
        });
        let remove_id = id.clone();
        let remove_barrier = barrier.clone();
        let remover = std::thread::spawn(move || {
            remove_barrier.wait();
            block_on(remover.remove(&remove_id))
        });
        barrier.wait();
        block_on(second_remover.remove(&id))?;
        match writer.join().map_err(|_| "checksum writer panicked")? {
            Ok(()) | Err(Error::UploadNotFound(_)) => {}
            Err(error) => return Err(error.into()),
        }
        remover.join().map_err(|_| "checksum remover panicked")??;
        check(
            matches!(
                block_on(registry.get_part_checksums(&id, &[part(1, 1)])),
                Err(Error::UploadNotFound(_))
            ),
            "removed session remained readable",
        )?;
    }
    check(
        database.open_tree("s3-multipart-checksums")?.is_empty(),
        "late checksum survived removal",
    )?;
    check(
        database
            .open_tree("s3-multipart-checksum-cleanup")?
            .is_empty(),
        "concurrent cleanup marker remained",
    )
}
