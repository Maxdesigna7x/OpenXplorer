// SPDX-License-Identifier: AGPL-3.0-only
//! End-to-end tests using the system codec and disposable local files.
use gio::prelude::*;
use ox_core::archive::{
    ArchiveError, CompressionRequest, ExtractionRequest, GioArchiveOpener, GioExtractionOutput,
    ZipCompressor, ZipExtractor,
};
use ox_core::gio_node::GioNode;
use ox_core::transfer::{Cancellation, Node, NodeFactory};
use std::{fs, sync::Arc};

#[test]
fn seven_zip_round_trip() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let folder = root.join("á folder");
    fs::create_dir_all(folder.join("empty")).unwrap();
    fs::write(folder.join("one.txt"), b"first").unwrap();
    fs::write(folder.join("-name"), b"second").unwrap();
    fs::write(folder.join("zero"), b"").unwrap();
    std::os::unix::fs::symlink("one.txt", folder.join("link")).unwrap();
    let destination_uri = gio::File::for_path(root).uri().to_string();
    let cancel = Cancellation::new();
    let request = CompressionRequest {
        uris: vec![gio::File::for_path(folder).uri().to_string()],
        destination_uri: destination_uri.clone(),
        archive_name: "bundle.7z".into(),
    };
    let result = ZipCompressor::new().compress(&request, &cancel);
    if matches!(result, Err(ArchiveError::MissingSevenZip)) {
        assert!(!root.join("bundle.7z").exists());
        return;
    }
    let created = result.unwrap();
    assert_eq!(created.skipped_count, 1);
    assert_eq!(
        &fs::read(root.join("bundle.7z")).unwrap()[..6],
        b"7z\xbc\xaf\x27\x1c"
    );
    let factory: NodeFactory = Arc::new(|uri: &str| Ok(Box::new(GioNode::new(uri)) as Box<dyn Node>));
    let mut extractor = ZipExtractor::new(Arc::new(GioArchiveOpener), factory, Arc::new(GioExtractionOutput));
    let request = ExtractionRequest {
        archive_uri: created.uri,
        destination_uri,
        folder_name: "out".into(),
    };
    assert_eq!(
        extractor
            .inspect(&request.archive_uri, &cancel)
            .unwrap()
            .file_count,
        3
    );
    extractor.extract(&request, &cancel).unwrap();
    let out = root.join("out/á folder");
    assert_eq!(fs::read(out.join("one.txt")).unwrap(), b"first");
    assert_eq!(fs::read(out.join("-name")).unwrap(), b"second");
    assert!(out.join("empty").is_dir());
    assert!(!out.join("link").exists());
    assert_eq!(
        extractor.extract(&request, &cancel).unwrap_err(),
        ArchiveError::DestinationExists
    );
}
