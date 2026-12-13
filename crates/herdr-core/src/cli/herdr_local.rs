//! Continue a local status wait when an update replaces the core.
use super::*;
use std::time::Instant;

pub(super) fn wait(paths: &Paths, mut p: WaitParams) -> Result<Value, RpcError> {
    // A name can change hands. Output matching depends on bytes seen by the old core.
    let target = p.terminal.as_deref().or(p.caller.as_deref());
    // Only the parent has a saved record of which child updates it has seen.
    let observing_news = matches!(p.children, Some(crate::api::Children::Any | crate::api::Children::Messages))
        && target != p.caller.as_deref();
    if observing_news || p.output.is_some() || target.and_then(crate::terminals::parse_id).is_none() {
        return call(paths, "terminal.wait", to(&p));
    }
    let mut stream = client::connect_or_start(paths)?;
    let start = Instant::now();
    let timeout = p.timeout.unwrap_or_else(|| crate::config::delivery(&paths.config).wait_timeout.unwrap_or(180.0));
    loop {
        let err = match client::call(&stream, "terminal.wait", to(&p)) {
            Ok(result) => return Ok(result),
            Err(err) => err,
        };
        // Only a closed connection can be resumed. Never start a stopped core.
        if p.timeout == Some(0.0) {
            return Err(client::explain_closed(paths, err));
        }
        stream = client::reconnect_closed(paths, err)?;
        p.timeout = Some((timeout - start.elapsed().as_secs_f64()).max(0.0));
    }
}
