//! Names of users and groups, from `/etc/names` (`name:uid:gid:home`) and `/etc/groups`
//! (`name:gid:member,member`), both readable by everyone; and the commands that show or change
//! ownership: chmod, chown, id, whoami.

use alloc::string::String;
use alloc::vec::Vec;

use libos::{eprintln, fs, println};

use crate::{fail, usage};

pub struct Users {
    users: Vec<(String, u32, u32)>,
    groups: Vec<(String, u32, Vec<String>)>,
}

impl Users {
    pub fn load() -> Users {
        let text = |p: &str| fs::read_to_string(p).unwrap_or_default();
        let fields = |l: &str| -> Vec<String> { l.split(':').map(String::from).collect() };
        let users = text("/etc/names")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(fields)
            .filter_map(|f| {
                Some((
                    f.first()?.clone(),
                    f.get(1)?.parse().ok()?,
                    f.get(2)?.parse().ok()?,
                ))
            })
            .collect();
        let groups = text("/etc/groups")
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(fields)
            .filter_map(|f| {
                let members = f.get(2).map_or(Vec::new(), |m| {
                    m.split(',')
                        .filter(|s| !s.is_empty())
                        .map(String::from)
                        .collect()
                });
                Some((f.first()?.clone(), f.get(1)?.parse().ok()?, members))
            })
            .collect();
        Users { users, groups }
    }

    pub fn user(&self, uid: u32) -> String {
        self.users
            .iter()
            .find(|(_, u, _)| *u == uid)
            .map_or_else(|| alloc::format!("{uid}"), |(n, _, _)| n.clone())
    }

    pub fn group(&self, gid: u32) -> String {
        self.groups
            .iter()
            .find(|(_, g, _)| *g == gid)
            .map_or_else(|| alloc::format!("{gid}"), |(n, _, _)| n.clone())
    }

    fn uid_of(&self, name: &str) -> Option<(u32, u32)> {
        self.users
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|&(_, u, g)| (u, g))
            .or_else(|| name.parse().ok().map(|u| (u, u32::MAX)))
    }

    fn gid_of(&self, name: &str) -> Option<u32> {
        self.groups
            .iter()
            .find(|(n, _, _)| n == name)
            .map(|&(_, g, _)| g)
            .or_else(|| name.parse().ok())
    }

    /// The groups `name` belongs to besides its primary one.
    fn member_of(&self, name: &str) -> Vec<u32> {
        self.groups
            .iter()
            .filter(|(_, _, m)| m.iter().any(|n| n == name))
            .map(|&(_, g, _)| g)
            .collect()
    }
}

/// `rwxr-x---` for permission bits, with `s`/`t` for setuid, setgid and sticky.
pub fn perm_string(perm: u16) -> String {
    let mut s = String::new();
    for (shift, special, mark) in [(6, 0o4000, 's'), (3, 0o2000, 's'), (0, 0o1000, 't')] {
        let p = perm >> shift;
        s.push(if p & 4 != 0 { 'r' } else { '-' });
        s.push(if p & 2 != 0 { 'w' } else { '-' });
        s.push(match (p & 1 != 0, perm & special != 0) {
            (true, true) => mark,
            (false, true) => mark.to_ascii_uppercase(),
            (true, false) => 'x',
            (false, false) => '-',
        });
    }
    s
}

pub fn run(cmd: &str, args: &[&str]) -> i64 {
    let users = Users::load();
    let me = libos::ids();
    match cmd {
        "whoami" => {
            println!("{}", users.user(me.uid));
            0
        }
        "id" => {
            let name = users.user(me.uid);
            let mut groups = alloc::vec![me.gid];
            groups.extend(users.member_of(&name).into_iter().filter(|&g| g != me.gid));
            let list: Vec<String> = groups
                .iter()
                .map(|&g| alloc::format!("{g}({})", users.group(g)))
                .collect();
            println!(
                "uid={}({name}) gid={}({}) groups={}",
                me.uid,
                me.gid,
                users.group(me.gid),
                list.join(",")
            );
            0
        }
        "chmod" => {
            let [mode, paths @ ..] = args else {
                return usage("chmod <octal mode> <path>...");
            };
            let Ok(perm) = u16::from_str_radix(mode, 8) else {
                return usage("chmod <octal mode, like 600 or 755> <path>...");
            };
            let mut code = 0;
            for p in paths {
                if let Err(e) = fs::chmod(p, perm & 0o7777) {
                    code = fail("chmod", p, e);
                }
            }
            code
        }
        "chown" => {
            let [owner, paths @ ..] = args else {
                return usage("chown <user>[:<group>] <path>...");
            };
            let (user, group) = owner
                .split_once(':')
                .map_or((*owner, None), |(u, g)| (u, Some(g)));
            let Some((uid, primary)) = users.uid_of(user) else {
                eprintln!("chown: no user {user}");
                return 1;
            };
            let gid = match group {
                Some(g) => match users.gid_of(g) {
                    Some(g) => g,
                    None => {
                        eprintln!("chown: no group {g}");
                        return 1;
                    }
                },
                None => primary,
            };
            let mut code = 0;
            for p in paths {
                if let Err(e) = fs::chown(p, uid, gid) {
                    code = fail("chown", p, e);
                }
            }
            code
        }
        _ => 127,
    }
}
