//! Registering on the secure server (`SecureConnectionProtocol`): the game sends its own station
//! URLs and gets its connection ID and its public address back.

use std::sync::Arc;

use grfs_protocols::secure_connection_service::secure_connection_protocol::*;
use quazal::prudp::ClientRegistry;
use quazal::rmc::types::QResult;
use quazal::rmc::types::StationURL;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::ClientInfo;
use quazal::Context;
use slog::info;
use slog::Logger;

struct SecureConnection {
    sessions: Arc<crate::sessions::Sessions>,
}

/// The connection ID and the address the server sees the player at. The game's tracking
/// principal registers its own connection too, so any signed-in principal may.
fn registered<CI>(ci: &ClientInfo<CI>, sid: u8, ty: u8) -> Result<(u32, StationURL), Error> {
    let pid = ci.user_id.ok_or(Error::AccessDenied)?;
    // The hosting player's own game is given to others where they reach this machine.
    crate::here::note_player(pid, ci.address().ip());
    let connection_id = ci.connection_id.ok_or(Error::InternalError)?.into();
    // As players elsewhere see it (on the server's own network: at its public address).
    let at = crate::here::seen(*ci.address());
    let url = format!("prudp:/address={};port={};sid={sid};type={ty}", at.ip(), at.port())
        .parse()
        .map_err(|_| Error::InternalError)?;
    Ok((connection_id, url))
}

impl<CI> SecureConnectionProtocolServerTrait<CI> for SecureConnection {
    fn register(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: RegisterRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<RegisterResponse, Error> {
        let (pid_connection_id, url_public) = registered(ci, 14, 2)?;
        info!(logger, "{:?} registered: {:?}", ci.user_id, request.vec_my_urls);
        Ok(RegisterResponse {
            return_value: QResult::Ok,
            pid_connection_id,
            url_public,
        })
    }

    fn register_ex(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: RegisterExRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<RegisterExResponse, Error> {
        let (pid_connection_id, url_public) = registered(ci, 15, 3)?;
        info!(logger, "{:?} registered: {:?}", ci.user_id, request.vec_my_urls);
        if let Some(pid) = ci.user_id {
            // Where other players reach this one: the addresses it gives that may be passed on
            // (and what the server sees, for NAT traversal).
            self.sessions.set_urls(pid, url_public.clone(), request.vec_my_urls);
            if let Some(signed_in) = self.sessions.reached_services_from(pid, *ci.address()) {
                info!(
                    logger,
                    "{pid:#x} signed in from {signed_in} and reached the services from {}: its connection gives each destination a port of its own, so its matches go through the relay (if there is one) from its first lobby",
                    ci.address()
                );
            }
        }
        Ok(RegisterExResponse {
            return_value: QResult::Ok,
            pid_connection_id,
            url_public,
        })
    }
}

pub fn new_protocol<CI: 'static>(sessions: Arc<crate::sessions::Sessions>) -> Box<dyn Protocol<CI>> {
    Box::new(SecureConnectionProtocolServer::new(SecureConnection { sessions }))
}
