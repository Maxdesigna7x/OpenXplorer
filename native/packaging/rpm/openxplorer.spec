# SPDX-License-Identifier: AGPL-3.0-only
# The RPM of the native app for Fedora and openSUSE. It builds the preview
# (openxplorer-native) unless rpmbuild is given
#   --define 'app_id io.winspace.Development'
# for the stable app, which the release replacing the Python app ships as
# openxplorer. The sources are the two archives native/tools/source_archive.py
# --vendor writes, so the build never uses the network.
# native/packaging/README.md explains the dependency grouping.

%{!?app_id: %global app_id io.winspace.Development.Native}
%if "%{app_id}" == "io.winspace.Development"
%global package_name openxplorer
%global summary_text Explorer-style local and SMB file manager
%else
%global package_name openxplorer-native
%global summary_text Preview of the native OpenXplorer file manager
%endif

# Cargo's release profile has no debug information, so there is nothing for
# a debuginfo package to hold.
%global debug_package %{nil}

Name:           %{package_name}
Version:        2.0.33
Release:        1%{?dist}
Summary:        %{summary_text}
# The program is AGPL-3.0-only; the Rust crates compiled into it are MIT,
# Apache-2.0 or both, and BSD-2-Clause for the EXIF reader (kamadak-exif
# and mutate_once), and their licences are installed beside it
# (rust-crates/INDEX.txt).
License:        AGPL-3.0-only AND MIT AND Apache-2.0 AND BSD-2-Clause
URL:            https://openxplorer.app
Source0:        openxplorer-%{version}.tar.gz
Source1:        openxplorer-%{version}-vendor.tar.gz

BuildRequires:  cargo >= 1.92
BuildRequires:  rust >= 1.92
BuildRequires:  pkgconfig(gtk4) >= 4.14
BuildRequires:  pkgconfig(sqlite3)
BuildRequires:  pkgconfig(libsoup-3.0)
BuildRequires:  pkgconfig(gstreamer-pbutils-1.0)
BuildRequires:  /usr/bin/glib-compile-resources
BuildRequires:  python3
BuildRequires:  /usr/bin/desktop-file-validate
BuildRequires:  /usr/bin/appstreamcli

# The linked libraries are found by RPM from the program itself.
Requires:       hicolor-icon-theme
# GVfs: SMB shares, phones, the Recycle Bin and the drive list.
Recommends:     gvfs
Recommends:     gvfs-fuse
%if 0%{?suse_version}
# openSUSE splits the SMB backend out of gvfs-backends.
Recommends:     gvfs-backends
Recommends:     gvfs-backend-samba
%else
Recommends:     gvfs-smb
Recommends:     gvfs-mtp
%endif
# GStreamer's base plug-ins, which read videos and audio files for the
# Details tab of Properties.
%if 0%{?suse_version}
Recommends:     gstreamer-plugins-base
Recommends:     gstreamer-plugins-good
%else
Recommends:     gstreamer1-plugins-base
Recommends:     gstreamer1-plugins-good
%endif
# The Secret Service that remembers SMB passwords.
Recommends:     gnome-keyring
# xdg-mime, which makes OpenXplorer the default file manager on request.
Recommends:     xdg-utils
# Open in archive manager.
Recommends:     file-roller
Recommends:     7zip
Recommends:     util-linux
# The Email portal backend that Share uses on GNOME; KDE Plasma's own
# portal backend has Email too.
Recommends:     xdg-desktop-portal-gtk
# pkexec, which asks for the administrator before the permanent-delete
# helper deletes a whole folder under admin://.
Recommends:     polkit
%if "%{app_id}" == "io.winspace.Development"
# mount.cifs, which the persistent SMB mount helper's units run.
Recommends:     cifs-utils
%endif

%description
A file manager with the look of Windows 11 File Explorer, drawn with native
GTK 4 widgets: tabs, a resizable sidebar, SMB shares and phones through GVfs,
indexed filename search and ZIP browsing. Installing it changes no default
applications, mounts or user data.

%prep
%autosetup -n openxplorer-%{version} -a 1
# Cargo takes every crate from the vendored folder instead of crates.io.
mkdir -p .cargo
cat > .cargo/config.toml <<'EOF'
[source.crates-io]
replace-with = "vendored-sources"

[source.vendored-sources]
directory = "vendor"
EOF

%build
export OX_APP_ID=%{app_id}
cargo build --release --locked --offline --manifest-path native/Cargo.toml \
    --package ox-app --bin openxplorer-native \
    --package ox-core --bin openxplorer-mount-share \
    --package ox-core --bin openxplorer-admin-delete

%install
# The shared install layout of every package format (native/tools/package_data.py).
python3 native/tools/package_data.py --app-id %{app_id} --layout fhs \
    --program native/target/release/openxplorer-native \
    --mount-helper native/target/release/openxplorer-mount-share \
    --admin-delete native/target/release/openxplorer-admin-delete --destdir %{buildroot}

%check
desktop-file-validate %{buildroot}%{_datadir}/applications/%{app_id}.desktop
appstreamcli validate --no-net %{buildroot}%{_datadir}/metainfo/%{app_id}.metainfo.xml

%files
%{_bindir}/%{name}
%{_datadir}/applications/%{app_id}.desktop
%{_datadir}/metainfo/%{app_id}.metainfo.xml
%{_datadir}/icons/hicolor/scalable/apps/%{app_id}.svg
%{_datadir}/dbus-1/services/%{app_id}.service
%{_datadir}/xdg-desktop-portal/portals/%{app_id}.portal
# Each channel's catalogue is named after its package (the gettext
# domain), so the preview and the stable app own one file each.
%{_datadir}/locale/zh_CN/LC_MESSAGES/%{name}.mo
%{_datadir}/licenses/%{name}/
# The permanent-delete helper and the polkit action pkexec checks before
# running it. The helper is not a command: it stays out of %{_bindir}.
%{_libexecdir}/%{name}/
%{_datadir}/polkit-1/actions/%{app_id}.policy
%if "%{app_id}" == "io.winspace.Development"
# The Python package's command names and the persistent SMB mount helper.
%{_bindir}/winspace
%{_bindir}/openxplorer-mount-share
%{_bindir}/winspace-mount-share
%endif

%changelog
* Thu Nov 26 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.19-1
- Publish and check the OpenXplorer RANDY update channels.

* Mon Nov 16 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.18-1
- OpenXplorer 2.0.18: thumbnails in network folders by default, one-click
  switching between command bar menus, the keyboard menu at the focused
  item, No ending a rename, Ctrl+A selecting only the name being renamed,
  and duplicated tabs next to the original.

* Tue Nov 10 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.17-1
- OpenXplorer 2.0.17: TAR archives browsed like folders and made from
  Compress to, resizing from inside a window's edges, resize cursors on
  Wayland without the desktop's cursor theme, Windows 11's message boxes,
  column menu and Choose Details, and its Shift+F10, Ctrl+T, Ctrl+W and
  Esc keys. Windows 11's Home page, tab menu and navigation pane are
  opt-in settings.

* Mon Nov 09 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.16-1
- OpenXplorer 2.0.16: Windows 11's search layout, file contents in the
  Preview pane, pastes that keep going past an unreadable item, Windows
  11's Compact view and group headings, more of its keyboard shortcuts,
  a tab menu from the keyboard, and an Open and Save dialog that keeps
  its size. (The password-free update helper is only in the Debian
  package.)

* Sun Nov 08 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.15-1
- OpenXplorer 2.0.15: Windows 11's layout for the command bar, right-click
  menus with labeled buttons, address bar suggestions, views, This PC,
  Properties, dialogs and progress window, Continue as administrator when
  an operation is denied, sandboxed desktop thumbnailers, pictures pasted
  as files, and no blank file list after a slow share opens.

* Thu Nov 05 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.14-1
- OpenXplorer 2.0.14: a notice when a new release is out, administrator
  folder deletes through a pinned walk, and no crash when a tab is dragged
  out on Wayland.

* Tue Nov 03 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.13-1
- OpenXplorer 2.0.13: administrator folder deletes are also refused on
  drives an ordinary user can mount or plug in.

* Tue Nov 03 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.12-1
- OpenXplorer 2.0.12: a Windows-style progress window, Windows 11's
  Properties windows, renaming several items at once, faster search, and
  administrator folder deletes refused when other accounts can change them.

* Mon Nov 02 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.11-1
- OpenXplorer 2.0.11: shown search results no longer refresh while the
  search cache changes, so a selected result stays selected.

* Fri Oct 30 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.10-1
- OpenXplorer 2.0.10: a Simplified Chinese translation, used when the
  desktop's language is Chinese.

* Thu Oct 29 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.9-1
- OpenXplorer 2.0.9: a name being renamed in place stays open through its
  own right-click menu, item check boxes are off by default, and a search
  word found only in the extension no longer matches.

* Fri Oct 23 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.8-1
- OpenXplorer 2.0.8: Folder Options, Explorer's Ctrl+E, Ctrl+D, F11 and
  Alt+P, a Share button that emails the selected files, Delete to the
  Recycle Bin wherever it works, no message after a file operation that
  succeeds or is cancelled, as in Windows Explorer (failures are still
  reported), and fixes for menus, dialogs, rename and copy errors.

* Fri Oct 23 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.7-1
- OpenXplorer 2.0.7: other apps' Open and Save dialogs, GTK 3 apps'
  included, as part of Make OpenXplorer default, OpenXplorer's own Format
  dialog for removable drives, faster deletes on shares, and fixes for moves
  between drives, Undo, server sign-out and stale search results.

* Tue Oct 13 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.6-1
- OpenXplorer 2.0.6: Brave's downloads, Save as PDF and uploads through
  OpenXplorer's Open and Save dialogs, an option for Brave to ask where to
  save each download, item check boxes shown on hover only while Ctrl is
  held (by default), and memory limits for archives, drags and search.

* Mon Oct 12 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.5-1
- OpenXplorer 2.0.5: copies, drags and new folders that work as in Windows
  Explorer, Size on disk in Properties, a warning before a rename changes an
  extension, Super+E on KDE Plasma and fixes for empty and read-only folders.

* Fri Oct 09 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.4-1
- OpenXplorer 2.0.4: item check boxes as in Windows 11, a redesigned
  Settings page, Open and Save dialogs that no longer wait on shares, and
  a fix for programs run by a drop on Windows drives (GHSA-9x68-px3w-xgg8).

* Tue Oct 06 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.3-1
- OpenXplorer 2.0.3: Group by as in Windows Explorer, safer copies and
  archives, read-only and disconnected drives, and steadier Open and Save
  dialogs.

* Sun Oct 04 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.2-1
- OpenXplorer 2.0.2: ZIPs open like folders, Extract all and the Open and
  Save dialogs work as in Windows, Compact view and collapsible sidebar
  sections.

* Fri Oct 02 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.1-1
- OpenXplorer 2.0.1: split panes, Compact view, folder tree, thumbnails,
  transfer jobs, more network protocols and optional file dialogs.

* Mon Sep 28 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 2.0.0-1
- OpenXplorer 2.0.0: the native GTK 4 app replaces the Python app.

* Mon Sep 28 2026 OpenXplorer contributors <openxplorer@users.noreply.github.com> - 0.1.0-1
- First packaged native preview.
