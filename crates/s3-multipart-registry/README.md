# S3 multipart registry

Stores immutable multipart upload sessions and per-stream checksums using sled
and Postcard. Implements
`traits::S3MultipartRegistry` through `LocalRegistry`, `RemoteRegistry` and the
`S3MultipartRegistry::{Local, Remote}` enum.

`create(upload)` generates a cryptographically random 128-bit identifier,
encoded as 32 lowercase hexadecimal ASCII characters. `MultipartUploadId`
validates this format during construction, parsing and deserialization.
Generated ID collisions are retried without overwriting existing sessions.

Each session contains `blob_id`, `bucket`, `key` and a `BTreeMap<String, String>`
of metadata. Store the content type under `content-type` in that map. Values
are preserved without interpretation or checks against a blob registry.

Two sled trees hold the session and its reverse blob mapping. Transactions
ensure that each registered blob has exactly one session. Duplicate blobs
return `Error::BlobAlreadyExists(blob_id)`. `get(id)` returns `None` when absent.
`remove(id)` atomically removes both mappings and records any pending checksum
cleanup. It succeeds when absent and never removes the blob. The blob can be
registered again after removal.

Part checksums use a separate sled tree. A `PartReference` contains an S3
`part_number` from 1 to 10,000 and an immutable `stream_id`. Each checksum is
keyed by `(upload_id, part_number, stream_id)`, so replacing a part does not
overwrite the checksum for its previous stream. All versions remain until the
session is removed. The session format and existing metadata remain unchanged.

`save_part_checksum(id, part, checksum)` stores raw bytes in a `Vec<u8>`, not
Base64 text. The checksum must contain 1 to 64 bytes. The adapter chooses the
session's algorithm and verifies its exact digest length and content. This
registry neither interprets the checksum configuration in metadata nor reads
the stream or blob. A transaction verifies that the session exists before
inserting the checksum. An identical retry succeeds; a different checksum for
the same reference returns `Error::ChecksumConflict(part)` without overwriting.

`get_part_checksums(id, parts)` accepts 1 to 10,000 distinct references and
returns a `BTreeMap<PartReference, Vec<u8>>`. Different streams for the same
part number are distinct references. Missing checksums are omitted. Both
checksum operations return `Error::UploadNotFound(id)` for an absent session.
Reads use a transaction to produce a snapshot, without reserving the session
or the blob references against subsequent changes.

Removal closes the session against new checksum writes before cleanup starts.
A fourth tree tracks pending cleanup with a generation number. After making
the removal durable, checksums are deleted in batches of at most 256 entries.
Generation checks protect against stale workers if an upload ID is reused.
Successful removal flushes the deletions and removes the cleanup marker.
An interrupted cleanup is resumed on another `remove(id)` or synchronously
when `LocalRegistry::new` opens the database. Existing databases need no
session migration; opening adds the checksum and cleanup trees.

`list(bucket, prefix, cursor, limit)` returns a `PageResult` with owned
`UploadRecord` entries and an optional `next_cursor`. Entries are sorted by key,
then upload ID, not creation time. The empty prefix selects all keys in the
bucket. Limits range from 1 to 1,000, defaulting to 1,000.

A `Cursor` carries the bucket, prefix and exclusive marker key. Its optional
upload ID resumes after that key/ID pair; without an ID, it skips every upload
for the marker key. A cursor may be used after its original session was removed,
but changing its bucket or prefix is rejected. Pages are not snapshots and do
not reserve sessions against creation or removal.

Listing scans the existing session tree on each call and retains at most the
requested limit plus one entry. It adds no index or stored fields and works
with existing databases. Local, Remote and relay calls share the same contract;
the List RPC uses the existing message limits and structured domain errors.

Successful mutations await a durable flush using the other registries' named
thread and oneshot pattern. Removal runs its flushes and cleanup on a dedicated
worker. A flush or transport failure does not imply rollback. Creating a blob
and registering its session are separate operations;
an error can leave an unregistered blob behind. Remote `create` calls are not
retried automatically after an uncertain result.

```rust
use std::collections::BTreeMap;
use s3_multipart_registry::{
    LocalRegistry, MultipartUpload, traits::S3MultipartRegistry as _,
};

async fn example() -> Result<(), s3_multipart_registry::Error> {
    let registry = LocalRegistry::new(sled::open("./data/s3-multipart-registry")?)?;
    let id = registry.create(MultipartUpload {
        blob_id: 42,
        bucket: "bucket".to_owned(),
        key: "file.txt".to_owned(),
        metadata: BTreeMap::from([("content-type".to_owned(), "text/plain".to_owned())]),
    }).await?;
    let _session = registry.get(&id).await?;
    registry.remove(&id).await?;
    Ok(())
}
```

Features default to local-only, without tonic or protoc. `cli` exposes
`S3MultipartRegistryConfig` for `#[command(flatten)]`. `grpc-client` enables
`RemoteRegistry::connect(Endpoint)`; `grpc-server` enables `GrpcService` and,
with `cli`, the standalone server. `grpc-tls` enables optional TLS. gRPC builds
require protoc. The wire protocol uses typed protobuf messages and 16-byte
big-endian blob and stream IDs. Both directions limit messages to 4 MiB.
The additive `SavePartChecksum` and `GetPartChecksums` RPCs preserve structured
domain errors, including conflicts and missing sessions, through relays.
Clients reject malformed, duplicate or unrequested checksum response entries.
Older servers return gRPC `Unimplemented` for the new methods; clients do not
fall back to another storage location or replay failed calls.

```sh
cargo run -p s3-multipart-registry --features cli,grpc-server -- \
  --listen 127.0.0.1:50056 \
  --s3-multipart-registry-path ./data/s3-multipart-registry
```

The defaults are `127.0.0.1:50056` and `./data/s3-multipart-registry`. Ctrl-C
requests graceful shutdown. CLI options use the `s3-multipart-registry` prefix
and environment variables `WD40_S3_MULTIPART_REGISTRY_PATH`,
`WD40_S3_MULTIPART_REGISTRY_ENDPOINT` and `WD40_S3_MULTIPART_REGISTRY_CA`.
Selecting an endpoint connects remotely without opening the local database,
including when serving a relay. The optional CA requires HTTPS. Server TLS
uses `--tls-cert` and `--tls-key`. Clients share a channel without application
retries, a mutex or local fallback.

This crate stores sessions. S3 authorization, request bucket/key matching,
blob creation, part content, completion and removal of blob data belong to
the caller.
There is no principal field, expiration or lifecycle state machine.
