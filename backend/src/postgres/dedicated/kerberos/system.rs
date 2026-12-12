//! Only the GSS implementation can see the system initiator credential.
//! Blocking calls never own the socket. Dropping a probe or timing out drops
//! the transport even if the platform's KDC request has not returned.
use super::{denied, Mechanism, Step, MAX_TOKEN};
use libgssapi::{
    context::{ClientCtx, CtxFlags, SecurityContext},
    credential::{Cred, CredUsage},
    name::Name,
    oid::{OidSet, GSS_MECH_KRB5, GSS_NT_HOSTBASED_SERVICE},
};
use std::io;
use tokio::sync::Semaphore;

static WORKERS: Semaphore = Semaphore::const_new(4);

pub(crate) struct Ticket {
    target: String,
    context: Option<ClientCtx>,
    encrypt: bool,
}

impl Ticket {
    pub(super) fn new(target: String) -> Self {
        Self {
            target,
            context: None,
            encrypt: false,
        }
    }

    pub(super) fn encrypted(target: String) -> Self {
        Self {
            encrypt: true,
            ..Self::new(target)
        }
    }
}

fn requested_flags(encrypt: bool) -> CtxFlags {
    let mut flags = CtxFlags::GSS_C_MUTUAL_FLAG;
    if encrypt {
        flags |= CtxFlags::GSS_C_CONF_FLAG
            | CtxFlags::GSS_C_INTEG_FLAG
            | CtxFlags::GSS_C_REPLAY_FLAG
            | CtxFlags::GSS_C_SEQUENCE_FLAG;
    }
    flags
}

fn initiate(target: &str, encrypt: bool) -> Result<ClientCtx, libgssapi::error::Error> {
    let mut mechs = OidSet::new()?;
    mechs.add(&GSS_MECH_KRB5)?;
    let name = Name::new(target.as_bytes(), Some(&GSS_NT_HOSTBASED_SERVICE))?;
    let credential = Cred::acquire(None, None, CredUsage::Initiate, Some(&mechs))?;
    Ok(ClientCtx::new(
        credential,
        name,
        requested_flags(encrypt),
        Some(&GSS_MECH_KRB5),
    ))
}

impl Mechanism for Ticket {
    async fn step(&mut self, token: Option<Vec<u8>>) -> io::Result<Step> {
        let permit = WORKERS.acquire().await.map_err(|_| denied())?;
        let target = self.target.clone();
        let encrypt = self.encrypt;
        let context = self.context.take();
        let (context, step) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let context = match context {
                Some(context) => context,
                None => initiate(&target, encrypt).map_err(|_| denied())?,
            };
            let output = context.step(token.as_deref()).map_err(|_| denied())?;
            let response = match output {
                Some(output) if output.len() <= MAX_TOKEN => output.to_vec(),
                Some(_) => return Err(denied()),
                None => Vec::new(),
            };
            // Mutual Kerberos requires a reply from the service. A context
            // established without a server token is never sufficient.
            let complete = token.is_some() && context.open().map_err(|_| denied())?;
            if complete {
                let flags = context.flags().map_err(|_| denied())?;
                if !flags.contains(requested_flags(encrypt))
                    || flags
                        .intersects(CtxFlags::GSS_C_DELEG_FLAG | CtxFlags::GSS_C_DELEG_POLICY_FLAG)
                    || context.mechanism().map_err(|_| denied())? != &GSS_MECH_KRB5
                {
                    return Err(denied());
                }
            }
            Ok((
                (encrypt || !complete).then_some(context),
                Step { response, complete },
            ))
        })
        .await
        .map_err(|_| denied())??;
        self.context = context;
        Ok(step)
    }
}

impl super::transport::Protection for Ticket {
    fn limit(&self, max: u32) -> io::Result<usize> {
        self.context
            .as_ref()
            .ok_or_else(denied)?
            .confidential_size_limit(max)
            .map(|size| size as usize)
            .map_err(|_| denied())
    }
    fn wrap(&self, clear: &[u8]) -> io::Result<Vec<u8>> {
        let (token, confidential) = self
            .context
            .as_ref()
            .ok_or_else(denied)?
            .wrap_with_confidentiality(clear)
            .map_err(|_| denied())?;
        if !confidential {
            return Err(denied());
        }
        Ok(token.to_vec())
    }
    fn unwrap(&self, token: &[u8]) -> io::Result<Vec<u8>> {
        let (clear, confidential) = self
            .context
            .as_ref()
            .ok_or_else(denied)?
            .unwrap_with_confidentiality(token)
            .map_err(|_| denied())?;
        if !confidential {
            return Err(denied());
        }
        Ok(clear.to_vec())
    }
}
