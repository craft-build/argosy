//! A scope's manifest: the one mutable file, and the commit point.

use std::collections::BTreeMap;
use std::fmt::{self, Write as _};
use std::path::Path;
use std::time::{Duration, SystemTime};
use std::{fs, io};

use super::error::{Result, StoreError, io_at};
use super::{Digest, files};

const FILE_NAME: &str = "MANIFEST";
const HEADER: &str = "argosy-manifest ";
const VERSION: u32 = 2;

/// What a pulled bundle was checked against when it was accepted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Integrity {
    /// An integrity sidecar was present and matched.
    Verified,
    /// The bundle ships no sidecar; the digests are Argosy's own.
    NoSidecar,
}

impl fmt::Display for Integrity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Verified => "verified",
            Self::NoSidecar => "no sidecar",
        })
    }
}

/// A pulled bundle as a scope lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Import {
    /// The bundle's content.
    pub pack: Digest,
    /// Exactly what was pulled, and what it was checked against.
    pub pin: Pin,
}

/// Where a pulled bundle came from and what was verified, field for field
/// what a `lockfile::LockEntry` records: `argosy.lock` is written back from
/// this, so the two can never disagree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pin {
    /// The git URL it was cloned from.
    pub url: String,
    /// The ref updates follow.
    pub reference: String,
    /// The resolved commit: 40 or 64 lowercase hex digits.
    pub commit: String,
    /// What integrity verification saw.
    pub integrity: Integrity,
}

impl Pin {
    /// Whether the pin can be written to a manifest line. Called before any
    /// pack is written, so a bad pin stores nothing.
    pub(super) fn check(&self) -> Result<()> {
        let invalid = |value: &str| StoreError::InvalidName {
            name: value.to_string(),
        };
        if !is_free_word(&self.url) {
            return Err(invalid(&self.url));
        }
        if !is_free_word(&self.reference) {
            return Err(invalid(&self.reference));
        }
        let hex = (self.commit.len() == 40 || self.commit.len() == 64)
            && self
                .commit
                .bytes()
                .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'));
        if hex {
            Ok(())
        } else {
            Err(invalid(&self.commit))
        }
    }
}

/// The local bundle as a manifest lists it: its pack, and when it became
/// the local bundle, which becomes [`Version::since`] once it is replaced.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Local {
    /// The bundle's content.
    pub pack: Digest,
    /// When it became the local bundle.
    pub since: SystemTime,
}

/// A superseded version of the local bundle, still on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    /// The version's pack.
    pub pack: Digest,
    /// When it became the local bundle: the day it was last written on is
    /// what retention goes by.
    pub since: SystemTime,
    /// When it stopped being current.
    pub saved: SystemTime,
}

/// Which packs a scope is made of. A scope never written to reads as the
/// default, generation 0.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// Goes up by one with every commit.
    pub generation: u64,
    /// The writable bundle; always `None` in the global scope.
    pub local: Option<Local>,
    /// Superseded local packs still on disk, newest first.
    pub previous: Vec<Version>,
    /// Pulled bundles by checkout name.
    pub imports: BTreeMap<String, Import>,
}

impl Manifest {
    pub(super) fn load(scope: &Path) -> Result<Self> {
        let path = scope.join(FILE_NAME);
        let text = match fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(io_at(&path)(error)),
        };
        // The version comes first: a newer format may checksum differently.
        let version = text
            .lines()
            .next()
            .and_then(|line| line.strip_prefix(HEADER))
            .and_then(|version| version.parse::<u32>().ok());
        let corrupt = |reason: &str| StoreError::Corrupt {
            path: path.clone(),
            reason: reason.to_string(),
        };
        match version {
            Some(VERSION) => {}
            Some(version) => return Err(StoreError::UnsupportedVersion { path, version }),
            None => return Err(corrupt("not a manifest")),
        }
        let (body, checksum) = text
            .trim_end()
            .rsplit_once("\nchecksum ")
            .ok_or_else(|| corrupt("no checksum"))?;
        if checksum.parse() != Ok(Digest::of(body.as_bytes())) {
            return Err(corrupt("checksum mismatch"));
        }
        Self::parse(body).ok_or_else(|| corrupt("unreadable entry"))
    }

    fn parse(body: &str) -> Option<Self> {
        let mut manifest = Self::default();
        for line in body.lines().skip(1) {
            let mut words = line.split(' ');
            match words.next()? {
                "generation" => manifest.generation = words.next()?.parse().ok()?,
                "local" => {
                    manifest.local = Some(Local {
                        pack: words.next()?.parse().ok()?,
                        since: unix_time(words.next()?)?,
                    });
                }
                "previous" => {
                    manifest.previous.push(Version {
                        pack: words.next()?.parse().ok()?,
                        since: unix_time(words.next()?)?,
                        saved: unix_time(words.next()?)?,
                    });
                }
                "import" => {
                    let name = words.next()?.to_string();
                    let pack = words.next()?.parse().ok()?;
                    let pin = Pin {
                        url: words.next()?.to_string(),
                        reference: words.next()?.to_string(),
                        commit: words.next()?.to_string(),
                        integrity: match [words.next(), words.next()] {
                            [Some("verified"), None] => Integrity::Verified,
                            [Some("no"), Some("sidecar")] => Integrity::NoSidecar,
                            _ => return None,
                        },
                    };
                    manifest.imports.insert(name, Import { pack, pin });
                }
                _ => return None,
            }
            if words.next().is_some() {
                return None;
            }
        }
        Some(manifest)
    }

    /// Whether `name` and `pin` can be written to a manifest line, without
    /// writing anything. [`Manifest::commit`] checks the same things.
    pub(super) fn check_import(name: &str, pin: &Pin) -> Result<()> {
        if !is_word(name) {
            return Err(StoreError::InvalidName {
                name: name.to_string(),
            });
        }
        pin.check()
    }

    /// Publishes this manifest as the scope's next generation. The caller holds
    /// the scope's lock, and every listed pack is already durable.
    pub(super) fn commit(&mut self, scope: &Path) -> Result<()> {
        // Names and commits become space-separated words.
        if let Some(name) = self.imports.keys().find(|n| !is_word(n)) {
            return Err(StoreError::InvalidName { name: name.clone() });
        }
        self.imports
            .values()
            .try_for_each(|import| import.pin.check())?;
        self.generation += 1;
        let mut body = format!("{HEADER}{VERSION}\ngeneration {}", self.generation);
        if let Some(local) = &self.local {
            let _ = write!(body, "\nlocal {} {}", local.pack, seconds(local.since));
        }
        for version in &self.previous {
            let _ = write!(
                body,
                "\nprevious {} {} {}",
                version.pack,
                seconds(version.since),
                seconds(version.saved)
            );
        }
        for (name, import) in &self.imports {
            let pin = &import.pin;
            let _ = write!(
                body,
                "\nimport {name} {} {} {} {} {}",
                import.pack, pin.url, pin.reference, pin.commit, pin.integrity
            );
        }
        let checksum = format!("\nchecksum {}\n", Digest::of(body.as_bytes()));
        files::write_atomic(
            scope,
            FILE_NAME,
            &[body.as_bytes(), checksum.as_bytes()],
            |_| Ok(()),
        )
    }
}

/// The time a manifest line names in seconds since the epoch; `None` for one
/// no clock can hold, which makes the manifest corrupt rather than panicking.
fn unix_time(secs: &str) -> Option<SystemTime> {
    SystemTime::UNIX_EPOCH.checked_add(Duration::from_secs(secs.parse().ok()?))
}

/// A time as a manifest line spells it.
fn seconds(time: SystemTime) -> u64 {
    time.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

/// The spelling argosy already requires of checkout names.
fn is_word(text: &str) -> bool {
    !text.is_empty()
        && text
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// A word a manifest line can hold: anything but whitespace and control
/// characters, which leaves URLs and refs their colons and slashes.
fn is_free_word(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| !c.is_whitespace() && !c.is_control())
}
