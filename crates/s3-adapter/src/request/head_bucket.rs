//! Buckets are policy prefixes in the adapter. Empty buckets have no object to probe.

use s3s::{
    S3Request, S3Response, S3Result,
    dto::{HeadBucketInput, HeadBucketOutput},
};

use crate::{S3Adapter, access::S3Access};

use super::list_objects_v2::{ListPolicy, list_policy};

pub(crate) async fn head_bucket_access(
    access: &S3Access,
    req: &mut S3Request<HeadBucketInput>,
) -> S3Result<()> {
    let policy = list_policy(access, req.credentials.as_ref(), &req.input.bucket, None).await?;
    reject_unsupported!("HeadBucket", req.input, expected_bucket_owner);
    req.extensions.insert(policy);
    Ok(())
}

pub(crate) async fn head_bucket(
    adapter: &S3Adapter,
    mut req: S3Request<HeadBucketInput>,
    #[cfg(feature = "metrics")] metrics: Option<crate::metrics::RequestMetrics>,
) -> S3Result<S3Response<HeadBucketOutput>> {
    if req.extensions.get::<ListPolicy>().is_none() {
        let access = S3Access::new(adapter.credentials.clone(), adapter.access.clone());
        head_bucket_access(&access, &mut req).await?;
    }
    success!(metrics);
    Ok(S3Response::new(HeadBucketOutput::default()))
}
