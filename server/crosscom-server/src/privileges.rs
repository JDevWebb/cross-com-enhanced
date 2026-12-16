//! What a player may do and has unlocked (`PrivilegesProtocol`).
//!
//! The list starts from the one the official servers gave every player, as recorded by the
//! Phoenix Network Future Soldier backend: playing online, and the pre-order and promotion
//! unlocks. The recorded account didn't have every promotion, and none can be had any more, so
//! the list also has the weapons the game locks behind the others (the M60 and RPK, four
//! pistols), and each player with Arctic Strike installed gets the pack's six weapons.
//!
//! The game keeps a table of what each privilege unlocks. It skips an id from 5000 to 5999
//! unless a condition of its own holds, and has a twin for each from 2000 that it never skips:
//! both are given.

use std::collections::HashMap;
use std::sync::Arc;

use grfs_protocols::privileges_service::privileges_protocol::*;
use grfs_protocols::privileges_service::types::Privilege;
use grfs_protocols::privileges_service::types::PrivilegeEx;
use quazal::prudp::ClientRegistry;
use quazal::rmc::types::QList;
use quazal::rmc::Error;
use quazal::rmc::Protocol;
use quazal::ClientInfo;
use quazal::Context;
use slog::Logger;

/// (ID, description); every one is permanent.
const PRIVILEGES: &[(u32, &str)] = &[
    (0x0001, "Allow to play online"),
    (0x03E8, "Engineer Head Variant 1"),
    (0x03E9, "Engineer Head Variant 2"),
    (0x03EA, "Engineer Head Variant 3"),
    (0x03EB, "Engineer Head Variant 4"),
    (0x03EC, "Engineer Head Variant 5"),
    (0x03ED, "Engineer Head Variant 6"),
    (0x03EE, "Engineer Head Variant 7"),
    (0x03EF, "Engineer Head Variant 8"),
    (0x03F0, "Rifleman Head Variant 1"),
    (0x03F1, "Rifleman Head Variant 2"),
    (0x03F2, "Rifleman Head Variant 3"),
    (0x03F3, "Rifleman Head Variant 4"),
    (0x03F4, "Rifleman Head Variant 5"),
    (0x03F5, "Rifleman Head Variant 6"),
    (0x03F6, "Rifleman Head Variant 7"),
    (0x03F7, "Rifleman Head Variant 8"),
    (0x03F8, "Scout Head Variant 1"),
    (0x03F9, "Scout Head Variant 2"),
    (0x03FA, "Scout Head Variant 3"),
    (0x03FB, "Scout Head Variant 4"),
    (0x03FC, "Scout Head Variant 5"),
    (0x03FD, "Scout Head Variant 6"),
    (0x03FE, "Scout Head Variant 7"),
    (0x03FF, "Scout Head Variant 8"),
    (0x0401, "Weapon AK47"),
    (0x0404, "Weapon M40A5"),
    (0x0405, "Weapon MK14"),
    (0x0406, "Weapon MN913"),
    (0x0410, "Map MH01 Tramway"),
    // The other two map unlocks (Guerrilla). Each has its own id and the 5xxx/2xxx promotion
    // twins: the game skips a 5xxx id unless its condition holds, so its 2xxx twin is given too.
    (0x041A, "Map unlock: Guerrilla (2)"),
    (0x047E, "Map unlock: Guerrilla (3)"),
    (6005, "Map unlock: Guerrilla (2)"),
    (2130, "Map unlock: Guerrilla (3)"),
    (0x0422, "Tiger Stripe Camo"),
    (0x0453, "Winter Digital Camo"),
    (0x13BA, "Unlock an R6 weapon skin"),
    (0x13C4, "Unlock a Tom Clancy weapon skin"),
    (0x13CE, "Unlock a Splinter Cell weapon skin"),
    (0x13D6, "Unknown privilege"),
    // The twins of the four above.
    (2050, "Unlock an R6 weapon skin"),
    (2060, "Unlock a Tom Clancy weapon skin"),
    (2070, "Unlock a Splinter Cell weapon skin"),
    (2065, "Unknown privilege"),
    // Weapons the recorded list didn't have.
    (6004, "Weapons M60 and RPK"),
    (5090, "Weapon Defender"),
    (5100, "Weapon Wild Boar"),
    (5110, "Weapon MP-412"),
    (5120, "Weapon Five-seveN"),
    (2090, "Weapon Defender"),
    (2100, "Weapon Wild Boar"),
    (2110, "Weapon MP-412"),
    (2120, "Weapon Five-seveN"),
    // The DLC packs. The game mounts a pack only when it holds the pack's ownership privilege,
    // 9001-9003 by the pack's index; without one, a match on that pack's maps (and Stockade,
    // Arctic Strike's mode, on any map) gets its host kicked for content it hasn't downloaded.
    (9001, "DLC 1 owned: Arctic Strike"),
    (9002, "DLC 2 owned"),
    (9003, "DLC 3 owned"),
    // Each dlc.ini's TrialPrivilegeID: trials only, they don't make a pack owned.
    (3000, "DLC 1 trial: Arctic Strike"),
    (3010, "DLC 2 trial"),
    (3020, "DLC 3 trial"),
];

/// Arctic Strike's six weapons (the F2000, OCP-11, Mk17 PDW, MP9, Type 05 JS and a sixth PDW)
/// in one privilege. Owning the pack (9001) only mounts it: the weapons are this one's, given to
/// a player whose client says the pack is installed.
const ARCTIC_WEAPONS: (u32, &str) = (6006, "DLC 1 weapons: Arctic Strike");

/// The privileges of a player whose game has `packs` (see `packs`; `None`: it didn't say).
fn of(packs: Option<u32>) -> Vec<(u32, &'static str)> {
    let mut list = PRIVILEGES.to_vec();
    if packs.is_some_and(|p| p & crate::packs::ARCTIC != 0) {
        list.push(ARCTIC_WEAPONS);
    }
    list
}

struct Privileges {
    packs: Arc<crate::packs::Packs>,
}

impl<CI> PrivilegesProtocolServerTrait<CI> for Privileges {
    fn get_privileges(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        _request: GetPrivilegesRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetPrivilegesResponse, Error> {
        let pid = crate::ticket::player(ci)?;
        let privileges = of(self.packs.player(pid))
            .into_iter()
            .map(|(id, d)| (id, Privilege { id, description: d.into() }))
            .collect::<HashMap<_, _>>();
        Ok(GetPrivilegesResponse { privileges })
    }

    fn get_expired_privileges(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        _request: GetExpiredPrivilegesRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetExpiredPrivilegesResponse, Error> {
        crate::ticket::player(ci)?;
        Ok(GetExpiredPrivilegesResponse {
            expired_privileges: QList(vec![]),
        })
    }

    fn get_privileges_ex(
        &self,
        _logger: &Logger,
        _ctx: &Context,
        ci: &mut ClientInfo<CI>,
        _request: GetPrivilegesExRequest,
        _client_registry: &ClientRegistry<CI>,
        _socket: &std::net::UdpSocket,
    ) -> Result<GetPrivilegesExResponse, Error> {
        let pid = crate::ticket::player(ci)?;
        let privileges_ex = of(self.packs.player(pid))
            .into_iter()
            .map(|(id, d)| PrivilegeEx {
                id,
                description: d.into(),
                duration: -1,
            })
            .collect();
        Ok(GetPrivilegesExResponse {
            privileges_ex: QList(privileges_ex),
        })
    }
}

pub fn new_protocol<CI: 'static>(packs: Arc<crate::packs::Packs>) -> Box<dyn Protocol<CI>> {
    Box::new(PrivilegesProtocolServer::new(Privileges { packs }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::packs::ARCTIC;
    use crate::packs::KHYBER;

    fn has(list: &[(u32, &str)], id: u32) -> bool {
        list.iter().any(|&(i, _)| i == id)
    }

    #[test]
    fn arctic_strikes_weapons_go_with_the_pack() {
        assert!(has(&of(Some(ARCTIC | KHYBER)), 6006));
        assert!(!has(&of(Some(KHYBER)), 6006));
        assert!(!has(&of(None), 6006), "a client that doesn't say");
        // Everyone gets the weapons no pack holds.
        for id in [6004, 5090, 2090, 5120, 2120, 2050, 2065] {
            assert!(has(&of(None), id), "{id}");
        }
    }

    #[test]
    fn the_other_guerrilla_maps_are_unlocked_everywhere() {
        for packs in [None, Some(ARCTIC), Some(KHYBER), Some(ARCTIC | KHYBER)] {
            let list = of(packs);
            for id in [1050, 6005, 1150, 2130] {
                assert!(has(&list, id), "{id} with packs {packs:?}");
            }
            assert!(list.len() < 199, "the profile keeps at most 199 ids");
        }
    }

    #[test]
    fn no_privilege_twice_and_none_of_the_everything_ids() {
        let list = of(Some(ARCTIC));
        let ids: std::collections::HashSet<u32> = list.iter().map(|&(i, _)| i).collect();
        assert_eq!(ids.len(), list.len());
        // 998 and 999 make the game unlock all it has; the profile keeps at most 199 ids.
        assert!(!ids.contains(&998) && !ids.contains(&999));
        assert!(list.len() < 199);
    }
}
