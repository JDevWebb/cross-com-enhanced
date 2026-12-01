//! What the game asks for while the main menu loads, from its generated protocols: title
//! storage content, the tracking configuration and the locale. Title storage answers that there's
//! nothing; tracking asks the game for what it knows about its matchmaking, which the server logs.
//! (Friends are in `social`.)

use grfs_protocols::localization_service::localization_protocol::*;
use grfs_protocols::title_storage::title_storage_protocol::*;
use grfs_protocols::tracking_service::tracking_protocol_3::*;
use grfs_protocols::tracking_service::types::TrackingInformation;
use quazal::prudp::ClientRegistry;
use quazal::rmc::types::QList;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::ClientInfo;
use quazal::Context;
use slog::debug;
use slog::info;
use slog::Logger;

use crate::ticket::player;

struct TitleStorage;

impl<CI> TitleStorageProtocolServerTrait<CI> for TitleStorage {
    fn browse_contents_by_type(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: BrowseContentsByTypeRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<BrowseContentsByTypeResponse, Error> {
        player(ci)?;
        info!(logger, "title storage: {:?} asked for (none served yet)", request.content_type);
        Ok(BrowseContentsByTypeResponse { contents: QList(vec![]) })
    }
}

/// The reports asked of each game: what it found and how its joins ended (`MM_RES`: its NAT
/// type, joins failed for a full lobby, a connection, its party or another reason, and the times
/// taken), disconnections and host changes, the starts and ends of matches, and the game's
/// version. The game sends only the tags named here; the others it has (a player's position,
/// shots and deaths) aren't asked for.
const TAGS: &[&str] = &[
    "GAME_START",
    "MM_RES",
    "MM_DISC",
    "MM_HOSTMIGR",
    "MM_MATCHSTART",
    "MM_MATCHSTOP",
    "FPSHOST_START",
    "FPSHOST_STOP",
    "FPSCLIENT_START",
    "FPSCLIENT_STOP",
];

/// The most reports logged from one call.
const MAX_TAGS: usize = 32;

/// The most of a report's text that's logged.
const MAX_LOGGED: usize = 600;

/// The game's tracking principal reports here: the tags asked for are logged.
#[derive(Default)]
struct Tracking {
    /// The number the next game's reports go under.
    next: std::sync::atomic::AtomicU32,
}

/// `text` as a log line takes it: printable, and no longer than [`MAX_LOGGED`].
fn logged(text: &str) -> String {
    text.chars().take(MAX_LOGGED).map(|c| if c.is_control() { ' ' } else { c }).collect()
}

fn report(logger: &Logger, tag: &str, attributes: &str) {
    info!(logger, "the game reports {}: {}", logged(tag), logged(attributes));
}

fn signed_in<CI>(ci: &ClientInfo<CI>) -> Result<u32, Error> {
    ci.user_id.ok_or(Error::AccessDenied)
}

impl<CI> TrackingProtocol3ServerTrait<CI> for Tracking {
    fn send_tag(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SendTagRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SendTagResponse, Error> {
        signed_in(ci)?;
        report(logger, &request.tag, &request.attributes);
        Ok(SendTagResponse)
    }

    fn send_tag_and_update_user_info(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SendTagAndUpdateUserInfoRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SendTagAndUpdateUserInfoResponse, Error> {
        signed_in(ci)?;
        report(logger, &request.tag, &request.attributes);
        Ok(SendTagAndUpdateUserInfoResponse)
    }

    /// Asked once tags are wanted, before the first: the number this game's reports go under.
    /// Nothing is known or kept about the player here, so the rest is empty.
    fn send_user_info(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        _request: SendUserInfoRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SendUserInfoResponse, Error> {
        signed_in(ci)?;
        let tracking_id = self.next.fetch_add(1, std::sync::atomic::Ordering::Relaxed).wrapping_add(1).max(1);
        debug!(logger, "tracking id {tracking_id}");
        Ok(SendUserInfoResponse {
            user_info: TrackingInformation {
                ipn: 0,
                user_id: String::new(),
                machine_id: String::new(),
                visitor_id: String::new(),
                uts_version: String::new(),
            },
            tracking_id,
        })
    }

    fn get_configuration(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        _request: GetConfigurationRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetConfigurationResponse, Error> {
        signed_in(ci)?;
        Ok(GetConfigurationResponse {
            tags: TAGS.iter().map(|&tag| tag.into()).collect(),
        })
    }

    fn send_tags(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SendTagsRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SendTagsResponse, Error> {
        signed_in(ci)?;
        for tag in request.tag_data.iter().take(MAX_TAGS) {
            report(logger, &tag.tag, &tag.attributes);
        }
        Ok(SendTagsResponse)
    }
}

struct Localization;

impl<CI> LocalizationProtocolServerTrait<CI> for Localization {
    fn get_locale_code(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        _request: GetLocaleCodeRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetLocaleCodeResponse, Error> {
        player(ci)?;
        Ok(GetLocaleCodeResponse { local_code: "en-US".into() })
    }

    fn set_locale_code(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: SetLocaleCodeRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<SetLocaleCodeResponse, Error> {
        player(ci)?;
        debug!(logger, "locale {:?}", request.local_code);
        Ok(SetLocaleCodeResponse)
    }
}

pub fn protocols<CI: 'static>() -> Vec<Box<dyn Protocol<CI>>> {
    vec![
        Box::new(TitleStorageProtocolServer::new(TitleStorage)),
        Box::new(TrackingProtocol3Server::new(Tracking::default())),
        Box::new(LocalizationProtocolServer::new(Localization)),
    ]
}
