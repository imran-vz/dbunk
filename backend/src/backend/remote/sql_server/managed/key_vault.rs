//! A Key Vault grant is distinct from the optional SQL login grant. Never
//! choose an identity from the SQL username, authenticated server or JDBC.
use super::{
    acquire_for, metadata_request, send, Request, StatusCode, Url, Uuid, Zeroizing, LIMIT, TIMEOUT,
    VAULT,
};
use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use serde::Deserialize;
use std::future::Future;

const VM: &str = "http://169.254.169.254/metadata/instance/compute/resourceId?api-version=2021-02-01&format=text";
const INVALID: &str = "Could not confirm the Key Vault tenant and VM identity. Check the configured identity and tenant ID";
const BAD_ID: &str = "For Key Vault VM identity, enter system or a user-assigned client UUID";

#[derive(Clone, Copy, PartialEq, Eq)]
pub(in crate::backend::remote::sql_server) enum Identity {
    System,
    User(Uuid),
}

impl Identity {
    pub(in crate::backend::remote::sql_server) fn parse(value: &str) -> Result<Self, &'static str> {
        if value.eq_ignore_ascii_case("system") {
            return Ok(Self::System);
        }
        let id = Uuid::parse_str(value).map_err(|_| BAD_ID)?;
        if id.is_nil() || !id.to_string().eq_ignore_ascii_case(value) {
            return Err(BAD_ID);
        }
        Ok(Self::User(id))
    }
}

// Key Vault authenticates the token and verifies its signature. Check IMDS's
// reflected identity before forwarding it. Claims can only veto a grant;
// they never select a URL, tenant, key or identity. Reject opaque grants.
fn matches_grant(token: &str, tenant: Uuid, identity: Identity, vm: Option<&str>) -> bool {
    #[derive(Deserialize)]
    struct Claims<'a> {
        tid: &'a str,
        aud: &'a str,
        appid: Option<&'a str>,
        azp: Option<&'a str>,
        xms_mirid: Option<&'a str>,
    }
    let mut pieces = token.split('.');
    let (Some(header), Some(payload), Some(signature), None) =
        (pieces.next(), pieces.next(), pieces.next(), pieces.next())
    else {
        return false;
    };
    if header.is_empty() || signature.is_empty() || token.len() > LIMIT {
        return false;
    }
    let Ok(bytes) = URL_SAFE_NO_PAD.decode(payload).map(Zeroizing::new) else {
        return false;
    };
    let Ok(claims) = serde_json::from_slice::<Claims<'_>>(&bytes) else {
        return false;
    };
    if !tenant.to_string().eq_ignore_ascii_case(claims.tid) || claims.aud != VAULT {
        return false;
    }
    match identity {
        Identity::User(id) => {
            let expected = id.to_string();
            (claims.appid.is_some() || claims.azp.is_some())
                && [claims.appid, claims.azp]
                    .into_iter()
                    .flatten()
                    .all(|observed| expected.eq_ignore_ascii_case(observed))
        }
        Identity::System => vm
            .zip(claims.xms_mirid)
            .is_some_and(|(resource, assigned)| {
                resource.starts_with('/')
                    && resource.eq_ignore_ascii_case(assigned)
                    && resource
                        .to_ascii_lowercase()
                        .contains("/providers/microsoft.compute/")
            }),
    }
}

async fn acquire<F>(
    identity: Identity,
    tenant: Uuid,
    mut get: impl FnMut(Request) -> F,
) -> Result<Zeroizing<String>, &'static str>
where
    F: Future<Output = Result<(StatusCode, Vec<u8>), ()>>,
{
    // With no client_id IMDS may silently use the sole user-assigned identity
    // if the VM does not have a system identity. Bind system to this VM's ID.
    let (id, vm) = match identity {
        Identity::User(id) => (Some(id), None),
        Identity::System => {
            let mut request = metadata_request(Url::parse(VM).map_err(|_| INVALID)?);
            request.headers_mut().insert(
                "accept",
                reqwest::header::HeaderValue::from_static("text/plain"),
            );
            let (status, bytes) = tokio::time::timeout(TIMEOUT, get(request))
                .await
                .map_err(|_| INVALID)?
                .map_err(|_| INVALID)?;
            if status != StatusCode::OK || bytes.is_empty() || bytes.len() > 4096 {
                return Err(INVALID);
            }
            (None, Some(String::from_utf8(bytes).map_err(|_| INVALID)?))
        }
    };
    let token = Zeroizing::new(acquire_for(VAULT, id, get).await.map_err(|_| INVALID)?);
    if !matches_grant(&token, tenant, identity, vm.as_deref().map(str::trim)) {
        return Err(INVALID);
    }
    Ok(token)
}

pub(in crate::backend::remote::sql_server) async fn vault_token(
    identity: Identity,
    tenant: Uuid,
) -> Result<Zeroizing<String>, &'static str> {
    acquire(identity, tenant, send).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{json, Value};

    const VM_ID: &str = "/subscriptions/ce2fd38a-c5de-48f6-bbff-ed075a050aef/resourceGroups/group/providers/Microsoft.Compute/virtualMachines/db";
    const USER_ID: &str = "/subscriptions/ce2fd38a-c5de-48f6-bbff-ed075a050aef/resourceGroups/group/providers/Microsoft.ManagedIdentity/userAssignedIdentities/reader";

    fn token(payload: Value) -> String {
        format!(
            "dummy.{}.placeholder",
            URL_SAFE_NO_PAD.encode(payload.to_string())
        )
    }

    #[tokio::test]
    async fn vm_and_named_identity_grants_are_scoped_to_the_vault_only() {
        let tenant = Uuid::new_v4();
        let id = Uuid::new_v4();
        for identity in [Identity::System, Identity::User(id)] {
            let is_system = identity == Identity::System;
            let grant = token(json!({
                "tid":tenant.to_string(),"aud":VAULT,"appid":id.to_string(),
                "xms_mirid":if is_system {VM_ID} else {USER_ID}
            }));
            let mut calls = 0;
            let result = acquire(identity,tenant,|request| {
                calls+=1;
                assert_eq!(request.method(), reqwest::Method::GET);
                assert_eq!(request.headers()["metadata"],"true");
                assert!(request.body().is_none() && !request.headers().contains_key("authorization"));
                let body = if is_system && calls == 1 {
                    assert_eq!(request.url().as_str(),VM);
                    VM_ID.as_bytes().to_vec()
                } else {
                    let mut url = request.url().clone();
                    let params = url.query_pairs().into_owned().collect::<std::collections::HashMap<_,_>>();
                    url.set_query(None);
                    assert_eq!(url.as_str(), super::super::IMDS);
                    assert_eq!(params["resource"], VAULT);
                    assert_eq!(params.get("client_id").cloned(), (!is_system).then(||id.to_string()));
                    json!({"resource":VAULT,"token_type":"Bearer","expires_on":4102444800u64,"client_id":id.to_string(),"access_token":grant}).to_string().into_bytes()
                };
                std::future::ready(Ok((StatusCode::OK,body)))
            }).await.unwrap();
            assert_eq!(calls, if is_system { 2 } else { 1 });
            assert_eq!(result.as_str(), grant.as_str());
        }
    }

    #[test]
    fn wrong_tenant_audience_or_assigned_identity_cannot_be_forwarded() {
        let tenant = Uuid::new_v4();
        let id = Uuid::new_v4();
        let user = Identity::User(id);
        let claims = json!({"tid":tenant.to_string(),"aud":VAULT,"appid":id.to_string(),"xms_mirid":USER_ID});
        assert!(!matches_grant(
            &token(claims.clone()),
            tenant,
            Identity::System,
            Some(VM_ID)
        ));
        assert!(!matches_grant("opaque", tenant, user, None));
        for (name, value) in [
            ("tid", Uuid::new_v4().to_string()),
            ("aud", super::super::RESOURCE.to_owned()),
            ("appid", Uuid::new_v4().to_string()),
            ("azp", Uuid::new_v4().to_string()),
        ] {
            let mut wrong = claims.clone();
            wrong[name] = value.into();
            assert!(!matches_grant(&token(wrong), tenant, user, None));
        }
    }
}
