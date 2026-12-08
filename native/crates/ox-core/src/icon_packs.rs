// SPDX-License-Identifier: AGPL-3.0-only
//! Downloads fixed revisions of upstream icon data into `OpenXplorer`'s data directory.

use std::fs::{self, File};
use std::io::{self, Read, Seek, Write};
use std::os::unix::fs::symlink;
use std::path::{Component, Path, PathBuf};

use flate2::read::GzDecoder;
use gio::prelude::*;
use soup::prelude::*;

use crate::settings::IconThemeChoice;

/// A reproducible set of icons from an official upstream repository.
#[derive(Debug)]
pub struct IconPack {
    /// Directory and GTK name of the icon theme.
    pub name: &'static str,
    url: &'static str,
    sha256: &'static str,
    bytes: u64,
    directories: &'static [&'static str],
}

const PAPIRUS: IconPack = IconPack {
    name: "Papirus-Dark",
    url: "https://codeload.github.com/PapirusDevelopmentTeam/papirus-icon-theme/tar.gz/5f8b701d7521e27b4859d7e4f9b0da4c423c036c",
    sha256: "d57b247be05c92cb7473680138e84741665be7abeca0fcad983ac58494195ea7",
    bytes: 33_007_834,
    directories: &["Papirus", "Papirus-Dark"],
};
const NUMIX: IconPack = IconPack {
    name: "Numix",
    url: "https://codeload.github.com/numixproject/numix-icon-theme/tar.gz/df8de01a9d022904c4668d12e4fa8fd547e177b5",
    sha256: "39bf24f9dc71c88c6d27b66f66524593ca50b7a6387f861e6a3058d4fc642170",
    bytes: 4_133_563,
    directories: &["Numix"],
};
const FLAT_REMIX: IconPack = IconPack {
    name: "Flat-Remix-Blue-Dark",
    url: "https://codeload.github.com/daniruiz/flat-remix/tar.gz/d9d882860c3284c255898eabf7ba6135960ad38a",
    sha256: "03d9fb5f5a9bd8b1051540625c418bf565f7961170abf27ab4f5fd744ede8986",
    bytes: 115_280_234,
    directories: &["Flat-Remix-Blue-Dark"],
};

/// Official pack for an explicit theme selection.
pub fn pack(choice: IconThemeChoice) -> Option<&'static IconPack> {
    match choice {
        IconThemeChoice::Desktop => None,
        IconThemeChoice::PapirusDark => Some(&PAPIRUS),
        IconThemeChoice::Numix => Some(&NUMIX),
        IconThemeChoice::FlatRemix => Some(&FLAT_REMIX),
    }
}

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

impl IconPack {
    /// `OpenXplorer`’s private search path for this pack.
    pub fn directory(&self) -> PathBuf {
        glib::user_data_dir()
            .join("winspace")
            .join("icon-themes")
            .join(self.name)
    }

    /// Download, verify and install this pack. Call from a worker thread.
    ///
    /// # Errors
    /// Returns an error if the transfer, verification or installation fails.
    pub fn install(&self) -> io::Result<()> {
        let destination = self.directory();
        if destination.join(self.name).join("index.theme").is_file() {
            return Ok(());
        }
        let parent = destination
            .parent()
            .ok_or_else(|| invalid("Invalid theme directory"))?;
        fs::create_dir_all(parent)?;

        let session = soup::Session::builder()
            .timeout(30)
            .user_agent("OpenXplorer")
            .build();
        let message = soup::Message::new("GET", self.url).map_err(io::Error::other)?;
        message.set_flags(soup::MessageFlags::NO_REDIRECT);
        let stream = session
            .send(&message, gio::Cancellable::NONE)
            .map_err(io::Error::other)?;
        if message.status() != soup::Status::Ok {
            return Err(io::Error::other(format!("HTTP {:?}", message.status())));
        }
        let mut stream = stream.into_read().take(self.bytes + 1);
        let mut archive = tempfile::tempfile_in(parent)?;
        let mut checksum =
            glib::Checksum::new(glib::ChecksumType::Sha256).ok_or_else(|| invalid("SHA-256 unavailable"))?;
        let mut buffer = vec![0; 64 * 1024];
        loop {
            let count = stream.read(&mut buffer)?;
            if count == 0 {
                break;
            }
            checksum.update(&buffer[..count]);
            archive.write_all(&buffer[..count])?;
        }
        if archive.stream_position()? != self.bytes || checksum.string().as_deref() != Some(self.sha256) {
            return Err(invalid("Icon theme download failed its integrity check"));
        }
        archive.rewind()?;

        let staging = tempfile::tempdir_in(parent)?;
        self.unpack(archive, staging.path())?;
        match fs::rename(staging.path(), &destination) {
            Ok(()) => Ok(()),
            Err(_) if destination.join(self.name).join("index.theme").is_file() => Ok(()),
            Err(error) => Err(error),
        }
    }

    fn unpack(&self, archive: impl Read, staging: &Path) -> io::Result<()> {
        let mut archive = tar::Archive::new(GzDecoder::new(archive));
        let mut aliases = Vec::new();
        for entry in archive.entries()? {
            let mut entry = entry?;
            let entry_path = entry.path()?;
            let mut components = entry_path.components();
            if !matches!(components.next(), Some(Component::Normal(_))) {
                return Err(invalid("Invalid icon archive path"));
            }
            let relative = components.as_path();
            let Some(Component::Normal(folder)) = relative.components().next() else {
                continue;
            };
            let in_theme = self.directories.iter().any(|name| folder == *name);
            let notice = matches!(
                relative.to_str(),
                Some("LICENSE" | "license" | "COPYING" | "AUTHORS")
            );
            if !in_theme && !notice {
                continue;
            }
            if !relative
                .components()
                .all(|part| matches!(part, Component::Normal(_)))
            {
                return Err(invalid("Invalid icon archive path"));
            }
            let path = staging.join(relative);
            let kind = entry.header().entry_type();
            if kind.is_dir() {
                fs::create_dir_all(path)?;
                continue;
            }
            let Some(parent) = path.parent() else {
                return Err(invalid("Invalid icon archive path"));
            };
            fs::create_dir_all(parent)?;
            if kind.is_symlink() {
                let name = entry
                    .link_name()?
                    .ok_or_else(|| invalid("Missing icon alias target"))?;
                if !confined_link(relative, &name) {
                    return Err(invalid("Icon alias leaves the theme directory"));
                }
                aliases.push((path, name.into_owned()));
            } else if kind.is_file() {
                io::copy(
                    &mut entry,
                    &mut File::options().write(true).create_new(true).open(path)?,
                )?;
            } else {
                return Err(invalid("Unsupported icon archive entry"));
            }
        }
        // No archive path can use a symlink as a parent during extraction.
        for (path, name) in aliases {
            symlink(name, path)?;
        }
        if self
            .directories
            .iter()
            .any(|name| !staging.join(name).join("index.theme").is_file())
        {
            return Err(invalid("Missing icon theme index"));
        }
        Ok(())
    }
}

fn confined_link(path: &Path, target: &Path) -> bool {
    let mut depth = path.components().count().saturating_sub(1);
    for component in target.components() {
        match component {
            Component::Normal(_) => depth += 1,
            Component::ParentDir if depth > 0 => depth -= 1,
            Component::CurDir => (),
            _ => return false,
        }
    }
    depth > 0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn icon_aliases_stay_within_the_staging_directory() {
        let path = Path::new("Papirus-Dark/16x16/places/folder.svg");
        assert!(confined_link(
            path,
            Path::new("../../../Papirus/16x16/places/folder.svg")
        ));
        assert!(!confined_link(path, Path::new("../../../../folder.svg")));
        assert!(!confined_link(path, Path::new("/tmp/folder.svg")));
    }

    #[test]
    fn verify_local_upstream_archives_when_supplied() {
        let Some(source) = std::env::var_os("OX_TEST_ICON_ARCHIVES") else {
            return;
        };
        for (filename, pack) in [
            ("papirus", &PAPIRUS),
            ("numix", &NUMIX),
            ("flat-remix", &FLAT_REMIX),
        ] {
            let archive = File::open(Path::new(&source).join(format!("{filename}.tar.gz"))).unwrap();
            let staging = tempfile::tempdir().unwrap();
            pack.unpack(archive, staging.path()).unwrap();
        }
    }
}
