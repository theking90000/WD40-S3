use s3s::{
    S3Request, S3Response, S3Result,
    dto::{GetBucketLocationInput, GetBucketLocationOutput},
};

use crate::{S3Adapter, access::S3Access};

use super::list_objects_v2::{ListPolicy, list_policy};

pub(crate) async fn get_bucket_location_access(
    access: &S3Access,
    req: &mut S3Request<GetBucketLocationInput>,
) -> S3Result<()> {
    let policy = list_policy(access, req.credentials.as_ref(), &req.input.bucket, None).await?;
    reject_unsupported!("GetBucketLocation", req.input, expected_bucket_owner);
    req.extensions.insert(policy);
    Ok(())
}

pub(crate) async fn get_bucket_location(
    adapter: &S3Adapter,
    mut req: S3Request<GetBucketLocationInput>,
    #[cfg(feature = "metrics")] metrics: Option<crate::metrics::RequestMetrics>,
) -> S3Result<S3Response<GetBucketLocationOutput>> {
    if req.extensions.get::<ListPolicy>().is_none() {
        let access = S3Access::new(adapter.credentials.clone(), adapter.access.clone());
        get_bucket_location_access(&access, &mut req).await?;
    }
    success!(metrics);
    // S3 uses an empty LocationConstraint for us-east-1.
    Ok(S3Response::new(GetBucketLocationOutput::default()))
}
