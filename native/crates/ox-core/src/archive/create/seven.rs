// SPDX-License-Identifier: AGPL-3.0-only
//! Copy the approved regular files into a private input tree. The codec
//! never walks the original selection or opens the final destination.
use std::fs::{self, File};
use std::io::Read;

use gio::prelude::*;

use super::{open_source, ArchiveError, Cancellation, CompressionPlan, ZipCompressor};
use crate::archive::{is_safe_member_name, seven_zip};

impl ZipCompressor {
    pub(super) fn write_seven(
        &mut self,
        plan: &CompressionPlan,
        output: &gio::FileOutputStream,
        format: &str,
        cancel: &Cancellation,
    ) -> Result<(), ArchiveError> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("items");
        fs::create_dir(&root)?;
        for (index, entry) in plan.entries.iter().enumerate() {
            cancel.check()?;
            if !is_safe_member_name(&entry.name) {
                return Err(ArchiveError::UnsafeMemberPath);
            }
            let path = root.join(&entry.name);
            if let Some(source) = &entry.source {
                let mut input = open_source(source, cancel)?;
                let file = File::create_new(path)?;
                let count = seven_zip::copy((&mut input).take(entry.size), &file, entry.size, cancel)?;
                if count != entry.size || input.read(&mut [0])? != 0 {
                    return Err(ArchiveError::SourceChanged);
                }
                if let Some(time) = entry
                    .modified
                    .and_then(|t| std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_secs(t)))
                {
                    file.set_modified(time)?;
                }
            } else {
                fs::create_dir(path)?;
            }
            self.report(
                format!("Preparing {}", entry.name),
                super::fraction(index as u64, plan.entries.len() as u64) * 0.5,
            );
        }
        self.report("7-Zip".to_owned(), 0.5);
        let level = format!("-mx={}", self.level.unwrap_or(5).min(9));
        seven_zip::run(
            &root,
            &["a", format, &level, "../result", "-y", "-bso0", "-sae", "."],
            u64::MAX,
            cancel,
        )?;
        let file = File::open(dir.path().join("result"))?;
        let mut writer = output.clone().upcast::<gio::OutputStream>().into_write();
        seven_zip::copy(file, &mut writer, u64::MAX, cancel)?;
        output.close(gio::Cancellable::NONE)?;
        Ok(())
    }
}
