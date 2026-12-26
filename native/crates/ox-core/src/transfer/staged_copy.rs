// SPDX-License-Identifier: AGPL-3.0-only
//! Copying one top-level item: build it in private staging, then publish it
//! under its final name. Ports the copy branch of `_run_items` in
//! `v2.0.0:desktop/operations.py`.
//!
//! Rules enforced here:
//! - XFER-001: a copy is built under an unguessable
//!   `.winspace-transfer-<32 hex>.part` name and published only when
//!   complete, so a partial copy is never visible under its final name.
//!   Local and network destinations get a private staging folder (created
//!   exclusively with `create_directory`, owner-only when local) holding
//!   `payload`.
//! - XFER-001: a single file going to an SMB share is itself built under
//!   that hidden name beside its final one, then renamed: the private
//!   folder would cost twice the round trips of the file. The name is
//!   created exclusively, so it is the engine's own from then on.
//! - XFER-021: device destinations (MTP) build the item itself under a
//!   hidden sibling name and publish it with a same-folder rename (MTP
//!   `SetObjectPropValue`). Uploads therefore never need MTP `MoveObject`,
//!   which devices such as Android 7 and 8 do not offer. A device's success
//!   report is never trusted: the final name must exist and the staged name
//!   must be gone.
//! - XFER-023: a copy within one device (MTP `CopyObject`) keeps the
//!   source's name whatever target is requested, so it is built under that
//!   name inside a private folder, renamed there, and moved out under the
//!   same name. As in the Python app, that last move needs MTP
//!   `MoveObject`; a device without it gets an error that says so.
//! - XFER-002: only staging this item created is recorded for cleanup: a
//!   failed exclusive `create_directory`, or an upload refused because its
//!   name exists, grants no right to delete anything.
//! - XFER-001: the staging stays private in messages too. An error names
//!   the final item, never the staging it was built in.
//! - A run that resumes an interrupted one takes the interrupted item's
//!   private folder back ([`ResumePoint`]) only while it is a folder under
//!   the same staging name and, locally, the very folder the engine made;
//!   from then on it is this item's staging, removed like any other on a
//!   failure. Every new private folder is recorded in the run's transfer
//!   journal, so a crash leaves it to resume or discard.

use std::ffi::{OsStr, OsString};

use super::cancellation::Cancellation;
use super::commit::{commit_replace, publish_staged, verify_installation};
use super::copy::Copier;
use super::engine::SharedAccounting;
use super::error::TransferError;
use super::item_failure::ItemFailures;
use super::journal::{ResumePoint, TransferJournal};
use super::modes::{secure_local_staging, DirectoryModes};
use super::names::{child_node, staging_name, PAYLOAD_NAME};
use super::node::{ItemIdentity, Node, NodeInfo, NodeKind, WriteGuard};
use super::options::Copying;
use super::parallel::{copy_workers, Workers};
use super::source_removal::CopiedItem;
use super::staged_name::StagedName;
use super::staging::{clean_staging, StagingPlace};
use super::types::{ConflictPolicy, Progress};
use super::unstorable::Unstorable;

/// Staging the engine created for one item.
pub(crate) enum Stage {
    /// The item itself under a hidden name beside its final name (device
    /// uploads, and single files on a share).
    Sibling(Box<dyn Node>),
    /// A private folder holding the item: `payload`, or the source's own
    /// name for a copy within one device.
    Folder {
        /// The private `.winspace-transfer-<hex>.part` folder.
        folder: Box<dyn Node>,
        /// The item being built inside it.
        item: Box<dyn Node>,
    },
}

impl Stage {
    /// What cleanup removes: the hidden item or the private folder.
    pub(crate) fn root(&self) -> &dyn Node {
        match self {
            Stage::Sibling(item) => item.as_ref(),
            Stage::Folder { folder, .. } => folder.as_ref(),
        }
    }

    /// The completed item that gets published.
    fn item(&self) -> &dyn Node {
        match self {
            Stage::Sibling(item) | Stage::Folder { item, .. } => item.as_ref(),
        }
    }
}

/// The staging one item owns, for cleanup after it finishes or fails.
#[derive(Default)]
pub(crate) struct ItemStaging {
    /// Set as soon as staging exists; cleared once nothing is left to remove.
    pub(crate) stage: Option<Stage>,
    /// Where the staging lives, which decides how cleanup is retried.
    pub(crate) place: StagingPlace,
    /// The local staging folder the engine created, recorded when it was
    /// made private; `None` for remote and device staging.
    pub(crate) created: Option<ItemIdentity>,
    /// Who the published item is, by device and inode, recorded before it
    /// was published and carried across publication: the staged item,
    /// which a rename keeps, and with Replace the folder it was merged
    /// into. A move by copying writes out only that item before it removes
    /// the original ([`Node::flush`]). Empty where the backend reports no
    /// identity.
    pub(crate) published: Vec<ItemIdentity>,
}

impl ItemStaging {
    /// Removes the private folder of a published copy.
    ///
    /// The folder is empty by then. A plain delete removes only an empty
    /// folder, so it can never take the published item with it.
    ///
    /// # Errors
    ///
    /// The backend's error; the folder then stays recorded for cleanup.
    pub(crate) fn remove_empty_folder(&mut self) -> Result<(), TransferError> {
        if let Some(stage) = &self.stage {
            stage.root().delete()?;
        }
        self.stage = None;
        Ok(())
    }
}

/// How one copy is staged, chosen from the destination's capabilities.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Layout {
    /// `payload` inside a private folder: local and network destinations.
    Payload,
    /// The item itself under a hidden sibling name: device uploads.
    Sibling,
    /// The file itself under a hidden sibling name, on a share.
    FileOnShare,
    /// The source's own name inside a private folder: a file copy within
    /// one device, where MTP `CopyObject` keeps the source name.
    SameDeviceCopy,
}

/// One top-level copy into `destination_folder` under the name
/// `destination`.
pub(crate) struct StagedCopy<'a> {
    /// The user's item; it is only read.
    pub(crate) source: &'a dyn Node,
    /// What `source` is, inspected without following links.
    pub(crate) source_kind: NodeKind,
    /// What else that inspection, made just before, said of `source`.
    pub(crate) source_info: &'a NodeInfo,
    /// The folder the copy is published in.
    pub(crate) destination_folder: &'a dyn Node,
    /// The final name, chosen by the conflict policy.
    pub(crate) destination: &'a dyn Node,
    /// Replace overwrites files and merges folders; every other policy
    /// publishes without overwriting.
    pub(crate) policy: ConflictPolicy,
    /// The user's cancellation, checked before each step of the copy.
    pub(crate) cancel: &'a Cancellation,
    /// Asked about every destination a Replace changes.
    pub(crate) guard: Option<&'a WriteGuard>,
    /// Asked about every existing folder a Replace merges into, when the
    /// item is written as administrator (OPS-047).
    pub(crate) merge_check: Option<&'a WriteGuard>,
    /// What the destination cannot store, and the user's answers about it
    /// (XFER-028).
    pub(crate) unstorable: &'a mut Unstorable,
    /// Asks about an entry inside a folder that cannot be copied
    /// (OPS-047).
    pub(crate) failures: &'a mut ItemFailures,
    /// Receives byte progress.
    pub(crate) emit: &'a mut dyn FnMut(Progress),
    /// The run's accounting, which a retried entry takes its bytes back
    /// from.
    pub(crate) accounting: &'a SharedAccounting,
    /// How files are copied and checked, and the run's speed limit.
    pub(crate) copying: &'a Copying,
    /// Receives every copied source item below `source` when the copy
    /// finishes a move (XFER-013); `None` for a plain copy.
    pub(crate) copied: Option<&'a mut Vec<CopiedItem>>,
    /// Records the staging, and a big file's checkpoints, when the run
    /// keeps a transfer journal.
    pub(crate) journal: Option<&'a TransferJournal>,
    /// The item an interrupted run was copying, when this run resumes it.
    pub(crate) resume: Option<&'a ResumePoint>,
}

impl StagedCopy<'_> {
    /// Builds, publishes and verifies the copy. `staging` receives the
    /// staging as soon as it exists, so the caller can clean it up on any
    /// failure.
    ///
    /// # Errors
    ///
    /// Any failure while staging, publishing or verifying. Nothing is
    /// visible under the final name unless publishing succeeded.
    ///
    /// Returns whether Replace overwrote or merged into an item that was
    /// there when the copy was published.
    pub(crate) fn run(mut self, staging: &mut ItemStaging) -> Result<bool, TransferError> {
        let resumed = self.resumable_staging()?;
        let stage_name = match &resumed {
            Some(folder) => folder.display_name(),
            None => staging_name()?,
        };
        let folder = self.destination_folder.child(OsStr::new(&stage_name));
        // Only a private folder holds the item under a name of its own; a
        // device builds the item itself as the staging, so its first
        // entries are real ones.
        let inner_names = match self.layout() {
            Layout::Payload => vec![OsString::from(PAYLOAD_NAME)],
            Layout::SameDeviceCopy => vec![self.source.name(), self.destination.name()],
            Layout::Sibling | Layout::FileOnShare => Vec::new(),
        };
        let inner: Vec<String> = inner_names
            .iter()
            .flat_map(|inner| spellings(folder.as_ref(), inner))
            .collect();
        let name = StagedName::new(&stage_name, &inner, &self.destination.display_name());
        self.build_and_publish(&name, staging, resumed)
            .map_err(|error| name.apply(error))
    }

    /// The private folder an interrupted run left for this item, when
    /// this run resumes it and may take it over: a payload copy into the
    /// same folder, and the folder is still a folder under its staging
    /// name and, where its identity was recorded, the very folder the
    /// engine made. Anything else is copied into new staging, and the old
    /// one is left for the resumed run's caller to clean up.
    fn resumable_staging(&self) -> Result<Option<Box<dyn Node>>, TransferError> {
        let Some(point) = self.resume.filter(|_| self.layout() == Layout::Payload) else {
            return Ok(None);
        };
        let Some(folder) = point.staging_for(self.source, self.destination_folder) else {
            return Ok(None);
        };
        let info = match folder.info(Some(self.cancel)) {
            Ok(info) => info,
            Err(error) if error.is_cancelled() => return Err(error),
            Err(_) => return Ok(None),
        };
        let same_folder = match point.staging_identity() {
            Some(recorded) => info.identity == Some(recorded),
            None => true,
        };
        Ok((info.kind == NodeKind::Directory && same_folder).then_some(folder))
    }

    /// [`Self::run`] with the staging named `name`, taking over the
    /// `resumed` private folder of an interrupted run when there is one.
    fn build_and_publish(
        &mut self,
        name: &StagedName,
        staging: &mut ItemStaging,
        resumed: Option<Box<dyn Node>>,
    ) -> Result<bool, TransferError> {
        let mut modes = DirectoryModes::default();
        staging.place = StagingPlace::of(self.destination_folder);
        let layout = self.layout();
        if layout == Layout::FileOnShare {
            staging.place = StagingPlace::BesideOnShare;
        }
        match (layout, resumed) {
            (Layout::Payload, Some(folder)) => self.build_resumed(folder, name, &mut modes, staging)?,
            (Layout::Sibling | Layout::FileOnShare, _) => self.build_sibling(name, &mut modes, staging)?,
            (Layout::Payload | Layout::SameDeviceCopy, _) => {
                self.build_in_folder(name, layout, &mut modes, staging)?;
            }
        }
        self.cancel.check()?;
        // Building succeeded, so the stage is recorded; this keeps that
        // invariant without a panic.
        let stage = staging.stage.as_ref().ok_or_else(|| {
            TransferError::failed(crate::i18n::gettext(
                "The copy was not staged. Nothing was published.",
            ))
        })?;
        let published = self.identities_to_publish(stage);
        let replaced = self
            .publish(stage, &mut modes)
            .map_err(|error| explain_publish_error(error, layout))?;
        staging.published = published;
        if staging.place == StagingPlace::Device {
            // XFER-021: a device's success report is not proof.
            verify_device_publication(stage, self.destination)?;
        }
        if matches!(stage, Stage::Sibling(_)) {
            // The staged item now is the published item: nothing is left
            // to clean up.
            staging.stage = None;
        }
        Ok(replaced)
    }

    /// Where this copy is built: a same-device file copy must follow MTP
    /// `CopyObject`, other device copies and single files on a share stage
    /// beside the final name, and everything else uses a private folder.
    fn layout(&self) -> Layout {
        let is_file = self.source_kind != NodeKind::Directory;
        if is_file && self.source.native_copy_keeps_name(self.destination_folder) {
            Layout::SameDeviceCopy
        } else if self.destination_folder.has_sibling_staging() {
            Layout::Sibling
        } else if self.source_kind == NodeKind::File && self.destination_folder.is_on_share() {
            Layout::FileOnShare
        } else {
            Layout::Payload
        }
    }

    /// XFER-021: builds the item itself under the hidden name `name`
    /// beside its final name.
    fn build_sibling(
        &mut self,
        name: &StagedName,
        modes: &mut DirectoryModes,
        staging: &mut ItemStaging,
    ) -> Result<(), TransferError> {
        let staged_item = child_node(self.destination_folder, name.stage())?;
        // Nothing can exist under a fresh random name unless another program
        // created it, and then it is not ours to use or remove. A share
        // refuses to create a taken name in the same step.
        if !self.destination_folder.is_on_share() && staged_item.exists(Some(self.cancel)) {
            return Err(TransferError::failed(crate::i18n::gettext(
                "Could not reserve a private staging name. Nothing was changed.",
            )));
        }
        let mut copier = Copier::new(
            self.cancel,
            name,
            modes,
            &mut *self.unstorable,
            &mut *self.emit,
            self.copying,
        )
        .accounting(self.accounting)
        .recording(self.copied.as_deref_mut())
        .asking(&mut *self.failures)
        .guarded(self.guard, staged_item.as_ref(), self.destination);
        if self.source_kind == NodeKind::Directory {
            // XFER-002: a failed exclusive folder creation grants no right to
            // clean up this path.
            staged_item.create_directory(Some(self.cancel))?;
            let stage = staging.stage.insert(Stage::Sibling(staged_item));
            return copier.copy_children(self.source, stage.item(), 1);
        }
        // Recorded before copying, so a failed or cancelled upload is removed.
        let stage = staging.stage.insert(Stage::Sibling(staged_item));
        if let Some(journal) = self
            .journal
            .filter(|_| staging.place == StagingPlace::BesideOnShare)
        {
            journal.staging_created(stage.root(), None);
        }
        let uploaded = copier.copy_selected(self.source, self.source_info, stage.item());
        if matches!(uploaded, Err(TransferError::Exists(_))) {
            // XFER-002: the copy never overwrites, so another program took
            // the name after the check above, and its item must survive
            // cleanup.
            staging.stage = None;
        }
        uploaded
    }

    /// Builds the item inside a new private folder named `name`.
    fn build_in_folder(
        &mut self,
        name: &StagedName,
        layout: Layout,
        modes: &mut DirectoryModes,
        staging: &mut ItemStaging,
    ) -> Result<(), TransferError> {
        let folder = child_node(self.destination_folder, name.stage())?;
        // XFER-023: a copy within one MTP device runs as CopyObject, which
        // keeps the SOURCE name whatever target is requested: copy under
        // that name.
        let item_name = if layout == Layout::SameDeviceCopy {
            self.source.name()
        } else {
            OsString::from(PAYLOAD_NAME)
        };
        let item = child_node(folder.as_ref(), item_name)?;
        // XFER-002: reserve a private namespace. A failed folder creation
        // never grants permission to delete that name during cleanup.
        folder.create_directory(Some(self.cancel))?;
        let stage = staging.stage.insert(Stage::Folder { folder, item });
        // XFER-004: the folder that was made private is the only one cleanup
        // may empty.
        staging.created = secure_local_staging(stage.root())?;
        let workers = self.workers(layout);
        if let Some(journal) = self.journal {
            journal.staging_created(stage.root(), staging.created);
        }
        let mut copier = Copier::new(
            self.cancel,
            name,
            modes,
            &mut *self.unstorable,
            &mut *self.emit,
            self.copying,
        )
        .accounting(self.accounting)
        .recording(self.copied.as_deref_mut())
        .asking(&mut *self.failures)
        .guarded(self.guard, stage.item(), self.destination)
        .parallel(workers)
        .journaled(self.journal);
        copier.copy_selected(self.source, self.source_info, stage.item())?;
        if layout == Layout::SameDeviceCopy {
            self.rename_device_copy(stage)?;
        }
        Ok(())
    }

    /// Takes over `folder`, the private folder an interrupted run left for
    /// this item, and builds the item in it: a big file continues from its
    /// checkpoint where everything still matches, anything else is copied
    /// again from its start.
    fn build_resumed(
        &mut self,
        folder: Box<dyn Node>,
        name: &StagedName,
        modes: &mut DirectoryModes,
        staging: &mut ItemStaging,
    ) -> Result<(), TransferError> {
        let item = child_node(folder.as_ref(), OsStr::new(PAYLOAD_NAME))?;
        let Some(point) = self.resume else {
            return Err(TransferError::failed(crate::i18n::gettext(
                "The copy was not staged. Nothing was published.",
            )));
        };
        let identity = secure_local_staging(folder.as_ref())?;
        // XFER-002: only the folder the engine made is ever taken over, and
        // so removed on a failure.
        if point
            .staging_identity()
            .is_some_and(|recorded| identity != Some(recorded))
        {
            return Err(TransferError::failed(crate::i18n::gettext(
                "The staging folder of the interrupted copy was replaced, so it was not used. Nothing \
                 was published.",
            )));
        }
        point.adopt();
        let stage = staging.stage.insert(Stage::Folder { folder, item });
        staging.created = identity;
        if let Some(journal) = self.journal {
            journal.staging_created(stage.root(), staging.created);
        }
        let resume = point.file().filter(|_| self.source_kind == NodeKind::File);
        // A folder copied again from its start is copied as a new one is.
        let workers = self.workers(Layout::Payload);
        let mut copier = Copier::new(
            self.cancel,
            name,
            modes,
            &mut *self.unstorable,
            &mut *self.emit,
            self.copying,
        )
        .accounting(self.accounting)
        .recording(self.copied.as_deref_mut())
        .asking(&mut *self.failures)
        .guarded(self.guard, stage.item(), self.destination)
        .parallel(workers)
        .journaled(self.journal)
        .resuming(resume);
        if resume.is_none() {
            // Nothing to continue: what the interrupted run copied goes.
            remove_partial_payload(stage.item())?;
        }
        copier.copy(self.source, stage.item(), 0)
    }

    /// Keep device staging and moves over SMB on the serial path.
    fn workers(&self, layout: Layout) -> Workers {
        if layout == Layout::Payload && self.source_kind == NodeKind::Directory {
            let workers = copy_workers(self.copying, self.source, self.destination_folder);
            if workers != Workers::Smb || self.copied.is_none() {
                return workers;
            }
        }
        Workers::Fixed(1)
    }

    /// Checks where a same-device copy landed and gives it its final name
    /// inside the private folder, so the later move out keeps the name.
    fn rename_device_copy(&self, stage: &mut Stage) -> Result<(), TransferError> {
        let Stage::Folder { folder, item } = stage else {
            return Ok(());
        };
        // XFER-023: a device's success report is not proof that the copy
        // exists where the private folder expects it.
        if !item.exists(Some(self.cancel)) {
            return Err(TransferError::failed(crate::i18n::gettext(
                "The device did not place the copy in its private staging folder. \
                 Nothing was published.",
            )));
        }
        let final_name = self.destination.name();
        if final_name != self.source.name() {
            let renamed = child_node(folder.as_ref(), final_name)?;
            item.move_native(renamed.as_ref(), Some(self.cancel))?;
            *item = renamed;
        }
        Ok(())
    }

    /// Who the item at the final name will be once `stage` is published,
    /// read before it is: the staged item, which the rename keeps, and
    /// with Replace a folder already there, which a staged folder is
    /// merged into ([`ItemStaging::published`]).
    fn identities_to_publish(&self, stage: &Stage) -> Vec<ItemIdentity> {
        // Only a local item is written out by who it is (`Node::flush`).
        if self.destination_folder.is_on_share() {
            return Vec::new();
        }
        let staged = stage.item().info(Some(self.cancel)).ok();
        let merged_into = (self.policy == ConflictPolicy::Replace)
            .then(|| self.destination.info(Some(self.cancel)).ok())
            .flatten()
            .filter(|info| info.kind == NodeKind::Directory);
        staged
            .into_iter()
            .chain(merged_into)
            .filter_map(|info| info.identity)
            .collect()
    }

    /// XFER-001: installs the completed item under its final name with a
    /// native rename in the destination folder. Replace is only reached
    /// after the user explicitly chose it; every other policy keeps the
    /// no-overwrite race guard (XFER-007).
    ///
    /// Returns whether Replace overwrote or merged into an item that was
    /// there ([`commit_replace`]).
    fn publish(&self, stage: &Stage, modes: &mut DirectoryModes) -> Result<bool, TransferError> {
        if self.policy == ConflictPolicy::Replace {
            commit_replace(
                stage.item(),
                self.destination,
                self.cancel,
                self.guard,
                Some(modes),
                self.merge_check,
            )
        } else {
            publish_staged(stage.item(), self.destination, modes, self.cancel).map(|()| false)
        }
    }
}

/// Removes what an interrupted run copied to `payload` in the staging
/// this run took over; nothing to do when there is none.
fn remove_partial_payload(payload: &dyn Node) -> Result<(), TransferError> {
    match payload.info(None) {
        Ok(_) => clean_staging(payload),
        Err(error) if error.is_not_found() => Ok(()),
        Err(error) => Err(error),
    }
}

/// How a message may spell the item `name` in `folder`: as the name
/// itself, and as the end of its URI, where a space is `%20`.
fn spellings(folder: &dyn Node, name: &OsStr) -> [String; 2] {
    let uri = folder.child(name).uri();
    let escaped = uri.rsplit('/').next().unwrap_or_default().to_owned();
    [name.to_string_lossy().into_owned(), escaped]
}

/// A copy within one device ends with a move out of its private folder
/// (MTP `MoveObject`), which devices such as Android 7 and 8 phones do not
/// offer. Their refusal is explained in those terms rather than as the
/// generic unsupported move, which blames a cross-filesystem move.
fn explain_publish_error(error: TransferError, layout: Layout) -> TransferError {
    let is_move_object_refusal =
        layout == Layout::SameDeviceCopy && matches!(error, TransferError::NotSupported(_));
    if !is_move_object_refusal {
        return error;
    }
    TransferError::NotSupported(crate::i18n::gettext(
        "This device cannot move items between folders, so a copy within the device \
         cannot be finished. Nothing was published. Copy the item to this computer \
         first, then copy it back to the device.",
    ))
}

/// Never trusts a device's success report for the final name.
///
/// MTP keeps resolving a moved item's old path until its folder is listed
/// again, so both parents are relisted before checking metadata. A query
/// failure is never mistaken for absence of the staged item.
fn verify_device_publication(stage: &Stage, destination: &dyn Node) -> Result<(), TransferError> {
    verify_installation(stage.item(), destination).map_err(|error| {
        TransferError::failed(crate::i18n::format_message(
            "The device reported success, but the copy could not be verified at {uri}. {error}",
            &[("uri", &destination.uri()), ("error", &(error).to_string())],
        ))
    })
}
