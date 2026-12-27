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

#[cfg(test)]
mod tests {
    use super::*;
    use access_controller::AccessController;
    use policy_registry::{
        Actions, Effect, Policy, PolicyRegistry, PrincipalSelector, ResourcePattern, Statement,
        traits::PolicyRegistry as _,
    };
    use s3_credentials_registry::{S3CredentialRegistry, traits::S3CredentialRegistry as _};
    use s3s::{S3ErrorCode, access::S3Access as _, auth::Credentials};

    #[tokio::test]
    async fn head_bucket_requires_list_on_the_bucket_root()
    -> Result<(), Box<dyn std::error::Error + Send + Sync>> {
        let db = sled::Config::new().temporary(true).open()?;
        let policies = PolicyRegistry::Local(policy_registry::LocalRegistry::new(db.clone())?);
        let credentials =
            S3CredentialRegistry::Local(s3_credentials_registry::LocalRegistry::new(db)?);
        let key = "k".repeat(20);
        let secret = "s".repeat(40);
        credentials
            .register_key(key.parse()?, secret.parse()?, 1)
            .await?;
        for (selector, prefix, actions) in [
            (PrincipalSelector::Specific(1), "private/", Actions::LIST),
            (
                PrincipalSelector::Everyone,
                "public/",
                Actions::READ | Actions::LIST,
            ),
            (PrincipalSelector::Everyone, "read-only/", Actions::READ),
            (PrincipalSelector::Everyone, "partial/sub/", Actions::LIST),
        ] {
            let id = policies
                .create_policy(Policy {
                    statements: vec![Statement {
                        effect: Effect::Allow,
                        actions,
                        resource: ResourcePattern::Prefix(prefix.into()),
                    }],
                })
                .await?;
            policies.attach(selector, id).await?;
        }
        let access = S3Access::new(credentials, AccessController::new(policies));
        let mut req = S3Request {
            input: HeadBucketInput::default(),
            method: "HEAD".parse()?,
            uri: "/".parse()?,
            headers: Default::default(),
            extensions: Default::default(),
            credentials: None,
            region: None,
            service: None,
            trailing_headers: None,
        };
        for bucket in ["private", "read-only", "partial", "unknown"] {
            req.input.bucket = bucket.into();
            assert_eq!(
                access.head_bucket(&mut req).await.unwrap_err().code(),
                &S3ErrorCode::AccessDenied,
                "{bucket}"
            );
        }
        req.input.bucket = "public".into();
        access.head_bucket(&mut req).await?;
        req.input.bucket = "private".into();
        req.credentials = Some(Credentials {
            access_key: key,
            secret_key: secret.into(),
        });
        access.head_bucket(&mut req).await?;
        req.input.expected_bucket_owner = Some("123456789012".into());
        assert_eq!(
            access.head_bucket(&mut req).await.unwrap_err().code(),
            &S3ErrorCode::NotImplemented
        );
        Ok(())
    }
}
