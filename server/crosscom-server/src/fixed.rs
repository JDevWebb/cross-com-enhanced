//! Protocols the game calls that aren't among its protocol declarations (so nothing is generated
//! for them), answered with fixed replies. A call to a method without an answer is logged with
//! its parameters, which is how the next ones are worked out. The IDs, methods and answers are the ones the
//! Phoenix Network backend found the game accepts; the method names follow Ghost Recon Online's
//! and Blacklist's versions of the same protocols.

use quazal::prudp::ClientRegistry;
use quazal::rmc::basic::ToStream;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::rmc::Request;
use quazal::ClientInfo;
use quazal::Context;
use slog::debug;
use slog::info;
use slog::Logger;

/// An empty list: just its count.
const EMPTY_LIST: [u8; 4] = [0, 0, 0, 0];

pub struct Method {
    pub id: u32,
    pub name: &'static str,
    /// The reply's parameters, encoded, from the request's.
    pub answer: fn(&[u8]) -> Vec<u8>,
}

/// Methods known and refused on purpose: (protocol, method, name). The game handles the refusal;
/// see each one's note in [`protocols`].
const DECLINED: &[(u16, u32, &str)] = &[(120, 8, "SetActionCompleted")];

fn declined(protocol: u16, method: u32) -> Option<&'static str> {
    DECLINED.iter().find(|&&(p, m, _)| p == protocol && m == method).map(|&(_, _, name)| name)
}

pub struct FixedProtocol {
    pub id: u16,
    pub name: &'static str,
    pub methods: &'static [Method],
}

impl<CI> Protocol<CI> for FixedProtocol {
    fn id(&self) -> u16 {
        self.id
    }

    fn name(&self) -> String {
        self.name.into()
    }

    fn num_methods(&self) -> u32 {
        self.methods.iter().map(|m| m.id).max().unwrap_or(0)
    }

    fn handle(
        &self,
        logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        request: &Request,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<Vec<u8>, Error> {
        crate::ticket::player(ci)?;
        if let Some(name) = declined(self.id, request.method_id) {
            debug!(
                logger,
                "{}.{name}: refused on purpose; parameters {}",
                self.name,
                hex(&request.parameters[..request.parameters.len().min(64)])
            );
            return Err(Error::Declined);
        }
        let Some(method) = self.methods.iter().find(|m| m.id == request.method_id) else {
            // These protocols carry game data (statistics, maps, clans), never credentials.
            let shown = &request.parameters[..request.parameters.len().min(512)];
            info!(
                logger,
                "{}.{} has no answer yet; parameters ({} bytes): {}",
                self.name,
                request.method_id,
                request.parameters.len(),
                hex(shown)
            );
            return Err(Error::UnknownMethod);
        };
        let answer = (method.answer)(&request.parameters);
        // Small requests and answers in full (a map category and its worlds, a dare request):
        // what the game asked for is how the answers are checked.
        if request.parameters.len() <= 64 && answer.len() <= 512 {
            debug!(logger, "{}.{}: fixed answer to {} is {}", self.name, method.name, hex(&request.parameters), hex(&answer));
        } else {
            debug!(logger, "{}.{}: fixed answer ({} bytes)", self.name, method.name, answer.len());
        }
        Ok(answer)
    }

    fn method_name(&self, method_id: u32) -> Option<String> {
        self.methods
            .iter()
            .find(|m| m.id == method_id)
            .map(|m| m.name)
            .or_else(|| declined(self.id, method_id))
            .map(Into::into)
    }
}

/// The time now, in Quazal's packed date-time: seconds in bits 0-5, minutes 6-11, hours 12-16,
/// day 17-21, month 22-25 and the year from bit 26. Misc.1 answers it (an 8-byte value, worked
/// out from the game's encoder); the game asks right after a match's map list.
pub(crate) fn server_time() -> u64 {
    let secs = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    packed_date_time(secs)
}

pub(crate) fn packed_date_time(unix: u64) -> u64 {
    let (days, rest) = (unix / 86_400, unix % 86_400);
    let (hour, minute, second) = (rest / 3600, rest / 60 % 60, rest % 60);
    // Days since 1970-01-01 to a civil date (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = (doy - (153 * mp + 2) / 5 + 1) as u64;
    let month = if mp < 10 { mp + 3 } else { mp - 9 } as u64;
    let year = (yoe + era * 400 + i64::from(month <= 2)) as u64;
    second | minute << 6 | hour << 12 | day << 17 | month << 22 | year << 26
}

/// The most players one per-player answer covers (the game asks about a lobby or a page of
/// search results).
const MAX_PLAYERS: usize = 256;

/// A list with one entry per player in a request that is a list<u32> of PIDs.
fn per_player(parameters: &[u8], entry: impl Fn(u32) -> Vec<u8>) -> Vec<u8> {
    let count = parameters.get(..4).map_or(0, |b| u32::from_le_bytes([b[0], b[1], b[2], b[3]])) as usize;
    let pids: Vec<u32> = parameters
        .get(4..)
        .unwrap_or_default()
        .chunks_exact(4)
        .take(count.min(MAX_PLAYERS))
        .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        .collect();
    #[allow(clippy::cast_possible_truncation)] // at most MAX_PLAYERS
    let mut out = (pids.len() as u32).to_le_bytes().to_vec();
    for pid in pids {
        out.extend(entry(pid));
    }
    out
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Every protocol answered this way.
pub fn protocols<CI: 'static>() -> Vec<Box<dyn Protocol<CI>>> {
    const PROTOCOLS: &[FixedProtocol] = &[
        FixedProtocol {
            id: 109,
            name: "RichPresenceProtocol",
            methods: &[
                Method {
                    id: 1,
                    name: "StartPresence",
                    answer: |_| Vec::new(),
                },
                // GetPresence(list<pid>) answers list<{ pid, connected: u8, phrase: u32, data:
                // u16-length bytes }>, matched by pid (from the game's decoder). Asked about
                // strangers too (Find Friends' results), so everyone shows as offline here;
                // friends' status comes with the friends list. The data stays empty: the game
                // copies it unchecked into a fixed buffer.
                Method {
                    id: 2,
                    name: "GetPresence",
                    answer: |parameters| per_player(parameters, |pid| [&pid.to_le_bytes()[..], &[0], &[0; 4], &[0; 2]].concat()),
                },
            ],
        },
        FixedProtocol {
            id: 111,
            name: "MiscProtocol",
            methods: &[
                Method {
                    id: 1,
                    name: "GetServerTime",
                    answer: |_| server_time().to_le_bytes().to_vec(),
                },
                Method {
                    id: 3,
                    name: "GetGenericSettings",
                    answer: |_| EMPTY_LIST.to_vec(),
                },
                // Both take one privilege ID and answer nothing; succeeding is the answer. 4
                // unlocks a reward or weapon skin, 5 a trial (IDs 3000-3499).
                Method {
                    id: 4,
                    name: "UnlockPrivilege",
                    answer: |_| Vec::new(),
                },
                Method {
                    id: 5,
                    name: "UnlockPrivilegeTrial",
                    answer: |_| Vec::new(),
                },
            ],
        },
        FixedProtocol {
            id: 120,
            name: "UplayWinProtocol",
            methods: &[
                Method {
                    id: 1,
                    name: "GetActions",
                    answer: |_| EMPTY_LIST.to_vec(),
                },
                Method {
                    id: 5,
                    name: "GetRewards",
                    answer: |_| EMPTY_LIST.to_vec(),
                },
                Method {
                    id: 7,
                    name: "UplayWelcome",
                    answer: |_| EMPTY_LIST.to_vec(),
                },
                // 8, SetActionCompleted, is refused on purpose (`DECLINED`): the game reports one
                // action it earned after a match (its code, "3", then "en-US" and "PC") and is
                // answered with that action's details, but there are none here. Refused, the game
                // carries on (seen after every match of a two-day internet pass).
                //
                // The game reports Uplay actions it has earned (after a level-up or a challenge,
                // say); there are no Uplay actions here, so none unlock: an empty list.
                Method {
                    id: 9,
                    name: "SetActionsCompleted",
                    answer: |_| EMPTY_LIST.to_vec(),
                },
            ],
        },
        FixedProtocol {
            id: 125,
            name: "TrackingExtensionProtocol",
            methods: &[Method {
                id: 1,
                name: "GetIsVIP",
                answer: |_| true.to_bytes(),
            }],
        },
        FixedProtocol {
            id: 5003,
            name: "OverlordCoreProtocol",
            // The game's settings: none, so it uses its defaults.
            methods: &[Method {
                id: 1,
                name: "GetSettings",
                answer: |_| EMPTY_LIST.to_vec(),
            }],
        },
    ];
    PROTOCOLS.iter().map(|p| Box::new(FixedProtocol { ..*p }) as Box<dyn Protocol<CI>>).collect()
}

#[cfg(test)]
mod tests {
    use super::declined;
    use super::packed_date_time;
    use super::per_player;
    use super::protocols;

    #[test]
    fn set_action_completed_is_declined_and_still_named() {
        assert_eq!(declined(120, 8), Some("SetActionCompleted"));
        assert_eq!(declined(120, 7), None, "UplayWelcome is answered");
        let uplay = protocols::<()>().into_iter().find(|p| p.id() == 120).unwrap();
        assert_eq!(uplay.method_name(8).as_deref(), Some("SetActionCompleted"));
        assert_eq!(uplay.method_name(7).as_deref(), Some("UplayWelcome"));
    }

    #[test]
    fn a_declined_call_gets_the_unknown_methods_code() {
        // What the game was answered before, and handles.
        assert_eq!(quazal::rmc::Error::Declined.to_error_code(), quazal::rmc::Error::UnknownMethod.to_error_code());
    }

    #[test]
    fn per_player_answers_one_entry_per_pid_asked() {
        let asked = [2u32, 0x10_0000, 0x10_0003].iter().flat_map(|v| v.to_le_bytes()).collect::<Vec<_>>();
        assert_eq!(per_player(&asked, |_| vec![0; 4]), [vec![2, 0, 0, 0], vec![0; 8]].concat());
        // As many as are really there, whatever the count says.
        assert_eq!(per_player(&[9, 0, 0, 0, 1, 0, 0, 0], |p| vec![p as u8]), vec![1, 0, 0, 0, 1]);
        assert_eq!(per_player(&[], |_| vec![1]), vec![0, 0, 0, 0]);
    }

    #[test]
    fn packs_a_date_the_quazal_way() {
        // 2026-10-29 13:45:30 UTC
        let t = packed_date_time(1_793_281_530);
        assert_eq!((t >> 26, t >> 22 & 0xf, t >> 17 & 0x1f), (2026, 10, 29));
        assert_eq!((t >> 12 & 0x1f, t >> 6 & 0x3f, t & 0x3f), (13, 45, 30));
        let leap = packed_date_time(951_782_400); // 2000-02-29 00:00:00
        assert_eq!((leap >> 26, leap >> 22 & 0xf, leap >> 17 & 0x1f), (2000, 2, 29));
    }
}
