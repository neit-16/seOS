//! Text commands: grep, head, tail, wc, sort, uniq. All stream their input in fixed
//! memory, except `sort`, which holds it (at most 4 MiB).

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use libos::{eprintln, println};

use crate::{Out, for_each_line, options};

const SORT_LIMIT: usize = 4 << 20;

fn count(values: &[(char, &str)], key: char, default: usize) -> Result<usize, i64> {
    match values.iter().rev().find(|(c, _)| *c == key) {
        None => Ok(default),
        Some((_, v)) => v.parse().map_err(|_| crate::usage("-n takes a number")),
    }
}

pub fn run(cmd: &str, args: &[&str]) -> i64 {
    let mut out = Out::new();
    let code = match cmd {
        "head" => {
            let (_, values, paths) = options(args, "n");
            let n = match count(&values, 'n', 10) {
                Ok(n) => n,
                Err(code) => return code,
            };
            let mut left = n;
            if n == 0 {
                0
            } else {
                for_each_line("head", &paths, |l| {
                    left -= 1;
                    out.line(l) && left > 0
                })
            }
        }
        "tail" => {
            let (_, values, paths) = options(args, "n");
            let n = match count(&values, 'n', 10) {
                Ok(n) => n,
                Err(code) => return code,
            };
            let mut last: VecDeque<Vec<u8>> = VecDeque::with_capacity(n);
            let code = for_each_line("tail", &paths, |l| {
                if n > 0 {
                    if last.len() == n {
                        last.pop_front();
                    }
                    last.push_back(l.to_vec());
                }
                true
            });
            for l in &last {
                if !out.line(l) {
                    break;
                }
            }
            code
        }
        "wc" => {
            let (flags, _, paths) = options(args, "");
            let all = !flags.contains(['l', 'w', 'c']);
            let (mut lines, mut words, mut bytes) = (0u64, 0u64, 0u64);
            let code = for_each_line("wc", &paths, |l| {
                lines += 1;
                bytes += l.len() as u64 + 1;
                words += l
                    .split(|b| b.is_ascii_whitespace())
                    .filter(|w| !w.is_empty())
                    .count() as u64;
                true
            });
            let mut parts = Vec::new();
            for (flag, v) in [('l', lines), ('w', words), ('c', bytes)] {
                if all || flags.contains(flag) {
                    parts.push(alloc::format!("{v}"));
                }
            }
            println!("{}", parts.join(" "));
            code
        }
        "grep" => {
            let (flags, _, rest) = options(args, "");
            let Some((&needle, paths)) = rest.split_first() else {
                return crate::usage("grep [-i] [-n] <text> [file]...");
            };
            let fold = flags.contains('i');
            let numbers = flags.contains('n');
            let needle: Vec<u8> = if fold {
                needle.bytes().map(|b| b.to_ascii_lowercase()).collect()
            } else {
                needle.as_bytes().to_vec()
            };
            let (mut n, mut found) = (0u64, false);
            let mut low = Vec::new();
            let code = for_each_line("grep", paths, |l| {
                n += 1;
                let hay = if fold {
                    low.clear();
                    low.extend(l.iter().map(|b| b.to_ascii_lowercase()));
                    &low[..]
                } else {
                    l
                };
                if needle.is_empty() || hay.windows(needle.len()).any(|w| w == needle) {
                    found = true;
                    if numbers {
                        let prefix = alloc::format!("{n}:");
                        if !out.write(prefix.as_bytes()) {
                            return false;
                        }
                    }
                    return out.line(l);
                }
                true
            });
            // Like grep: 1 when nothing matched, 2 on errors.
            if code != 0 {
                2
            } else if found {
                0
            } else {
                1
            }
        }
        "sort" => {
            let (_, _, paths) = options(args, "");
            let mut lines: Vec<Vec<u8>> = Vec::new();
            let (mut total, mut too_big) = (0usize, false);
            let code = for_each_line("sort", &paths, |l| {
                total += l.len() + 1;
                if total > SORT_LIMIT {
                    too_big = true;
                    return false;
                }
                lines.push(l.to_vec());
                true
            });
            if too_big {
                eprintln!(
                    "sort: input larger than {} MiB, the limit",
                    SORT_LIMIT >> 20
                );
                return 1;
            }
            lines.sort_unstable();
            for l in &lines {
                if !out.line(l) {
                    break;
                }
            }
            code
        }
        "uniq" => {
            let (_, _, paths) = options(args, "");
            let mut prev: Option<Vec<u8>> = None;
            for_each_line("uniq", &paths, |l| {
                if prev.as_deref() == Some(l) {
                    return true;
                }
                prev = Some(l.to_vec());
                out.line(l)
            })
        }
        _ => 127,
    };
    out.flush();
    code
}
