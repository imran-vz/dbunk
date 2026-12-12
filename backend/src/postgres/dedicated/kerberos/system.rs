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
}

impl Ticket {
    pub(super) fn new(target: String) -> Self {
        Self {
            target,
            context: None,
        }
    }
}

fn initiate(target: &str) -> Result<ClientCtx, libgssapi::error::Error> {
    let mut mechs = OidSet::new()?;
    mechs.add(&GSS_MECH_KRB5)?;
    let name = Name::new(target.as_bytes(), Some(&GSS_NT_HOSTBASED_SERVICE))?;
    let credential = Cred::acquire(None, None, CredUsage::Initiate, Some(&mechs))?;
    Ok(ClientCtx::new(
        credential,
        name,
        CtxFlags::GSS_C_MUTUAL_FLAG,
        Some(&GSS_MECH_KRB5),
    ))
}

impl Mechanism for Ticket {
    async fn step(&mut self, token: Option<Vec<u8>>) -> io::Result<Step> {
        let permit = WORKERS.acquire().await.map_err(|_| denied())?;
        let target = self.target.clone();
        let context = self.context.take();
        let (context, step) = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let context = match context {
                Some(context) => context,
                None => initiate(&target).map_err(|_| denied())?,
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
                if !flags.contains(CtxFlags::GSS_C_MUTUAL_FLAG)
                    || flags
                        .intersects(CtxFlags::GSS_C_DELEG_FLAG | CtxFlags::GSS_C_DELEG_POLICY_FLAG)
                    || context.mechanism().map_err(|_| denied())? != &GSS_MECH_KRB5
                {
                    return Err(denied());
                }
            }
            Ok(((!complete).then_some(context), Step { response, complete }))
        })
        .await
        .map_err(|_| denied())??;
        self.context = context;
        Ok(step)
    }
}
