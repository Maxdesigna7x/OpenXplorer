// SPDX-License-Identifier: AGPL-3.0-only
//! The command line the running instance receives: its options and
//! locations, read into one [`CommandRequest`].
//!
//! Ports `CLI_OPTIONS`, `argument_parser` and the parsing half of
//! `command_line` in `v2.0.0:desktop/winspace.py` (INT-004). A later launch hands
//! its whole command line and working directory to the running instance
//! and exits (INT-001), so relative paths are resolved against the
//! directory the command was typed in, not the running instance's.
//! `--version`, `--restart` and `--quit` are handled before the
//! application starts ([`crate::update::LaunchCheck`]).

use gtk::gio;
use gtk::glib;
use gtk::prelude::*;
use ox_core::location::{normalise_navigation, LocationError};
use ox_core::network::outside_location;

/// A command-line option the application registers, as `CLI_OPTIONS`
/// lists them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CommandOption {
    /// `--new-window`: the locations open in a window of their own.
    NewWindow,
    /// Opens This PC in a new window for a desktop shortcut.
    ThisPc,
    /// `--windows`: shows the list of open windows.
    Windows,
    /// `--settings`: opens Settings.
    Settings,
    /// `--select`: reveals the files in their folders.
    Select,
    /// `--filemanager-service`: starts the opted-in Show in folder
    /// service without a window.
    FileManagerService,
    /// `--software-rendering`: draws without the GPU. Only a first
    /// launch can choose GTK's renderer, before any window exists.
    SoftwareRendering,
    /// `--quit`: closes every window once file operations finish.
    Quit,
    /// `--split`: the window opens split, the locations paired into its
    /// panes (Dolphin's `--split`, INT-005).
    Split,
    /// `--background`: pre-warm and stay resident in the background with no window.
    Background,
}

impl CommandOption {
    /// Every option, in `CLI_OPTIONS` order.
    pub(super) const ALL: [Self; 10] = [
        Self::NewWindow,
        Self::ThisPc,
        Self::Windows,
        Self::Settings,
        Self::Select,
        Self::FileManagerService,
        Self::SoftwareRendering,
        Self::Quit,
        Self::Split,
        Self::Background,
    ];

    /// The option's long name, without the dashes.
    pub(super) const fn name(self) -> &'static str {
        match self {
            Self::NewWindow => "new-window",
            Self::ThisPc => "this-pc",
            Self::Windows => "windows",
            Self::Settings => "settings",
            Self::Select => "select",
            Self::FileManagerService => "filemanager-service",
            Self::SoftwareRendering => "software-rendering",
            Self::Quit => "quit",
            Self::Split => "split",
            Self::Background => "background",
        }
    }

    /// What `--help` says about the option, word for word from
    /// `CLI_OPTIONS`.
    pub(super) fn description(self) -> &'static str {
        match self {
            Self::NewWindow => ox_core::i18n::gettext_static("Create a separate OpenXplorer window"),
            Self::ThisPc => ox_core::i18n::gettext_static("Open This PC in a new window"),
            Self::Windows => ox_core::i18n::gettext_static("Show existing OpenXplorer windows"),
            Self::Settings => ox_core::i18n::gettext_static("Open Settings"),
            Self::Select => ox_core::i18n::gettext_static("Reveal files in their parent folders"),
            Self::FileManagerService => {
                ox_core::i18n::gettext_static("Start the opted-in FileManager1 service")
            }
            Self::SoftwareRendering => {
                ox_core::i18n::gettext_static("Use software rendering for a new window")
            }
            Self::Quit => {
                ox_core::i18n::gettext_static("Close all OpenXplorer windows after file operations finish")
            }
            Self::Split => ox_core::i18n::gettext_static("Show the locations side by side in split view"),
            Self::Background => {
                ox_core::i18n::gettext_static("Start ready in the background without opening a window")
            }
        }
    }
}

/// What the command line asks the running instance to do, in the order
/// `command_line` checks the options.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum CommandRequest {
    /// `--quit`.
    Quit,
    /// `--background`: stay resident with no window.
    Background,
    /// `--filemanager-service`.
    FileManagerService,
    /// `--select <files>`.
    Select(Vec<String>),
    /// `--windows`.
    Windows,
    /// `--settings`.
    Settings,
    /// `--split [locations]`, in a new window with `--new-window`.
    Split {
        /// The locations, paired into the panes of split tabs.
        locations: Vec<String>,
        /// `--new-window` was given too.
        new_window: bool,
    },
    /// `--new-window [locations]`.
    NewWindow(Vec<String>),
    /// Locations to open in the active window.
    Open(Vec<String>),
    /// A launch without options or locations.
    Activate,
}

/// Why a command line was refused. `Display` is printed to the terminal,
/// and the launch exits with status 2, as `argparse` errors did.
#[derive(Debug, thiserror::Error)]
pub(super) enum CommandLineError {
    /// `--select` without a file.
    #[error("{}", ox_core::i18n::gettext("--select needs a file path."))]
    SelectWithoutFile,
    /// A location the app cannot open.
    #[error(transparent)]
    Location(#[from] LocationError),
}

impl CommandRequest {
    /// Reads `command_line`: its options, and its locations resolved
    /// against its working directory.
    ///
    /// # Errors
    ///
    /// A [`CommandLineError`] for `--select` without a file or a location
    /// the app cannot open.
    pub(super) fn from_command_line(
        command_line: &gio::ApplicationCommandLine,
    ) -> Result<Self, CommandLineError> {
        let options = command_line.options_dict();
        let arguments = command_line.arguments();
        // GApplication removes parsed options, but preserves the first
        // `--` when later operands begin with a dash. Only that separator
        // is syntax; later `--` and option-like names remain file names.
        let mut passed_separator = false;
        let home = glib::home_dir();
        let locations = arguments
            .iter()
            .skip(1)
            .filter(|argument| {
                if !passed_separator && argument.as_os_str() == std::ffi::OsStr::new("--") {
                    passed_separator = true;
                    false
                } else {
                    true
                }
            })
            .map(|argument| command_line.create_file_for_arg(argument))
            .map(|file| normalise_navigation(&file.uri(), None, &home))
            .collect::<Result<Vec<_>, _>>()?;
        Self::from_options(|option| options.contains(option.name()), locations)
    }

    /// The request of a command line with the options `has_option` says
    /// are given, and `locations`.
    ///
    /// # Errors
    ///
    /// [`CommandLineError::SelectWithoutFile`].
    pub(super) fn from_options(
        has_option: impl Fn(CommandOption) -> bool,
        locations: Vec<String>,
    ) -> Result<Self, CommandLineError> {
        // A path inside the user's GVfs FUSE export opens at its share.
        let locations: Vec<String> = locations.into_iter().map(outside_location).collect();
        let request = if has_option(CommandOption::Quit) {
            Self::Quit
        } else if has_option(CommandOption::Background) {
            Self::Background
        } else if has_option(CommandOption::FileManagerService) {
            Self::FileManagerService
        } else if has_option(CommandOption::Select) {
            if locations.is_empty() {
                return Err(CommandLineError::SelectWithoutFile);
            }
            Self::Select(locations)
        } else if has_option(CommandOption::Windows) {
            Self::Windows
        } else if has_option(CommandOption::Settings) {
            Self::Settings
        } else if has_option(CommandOption::Split) {
            Self::Split {
                locations,
                new_window: has_option(CommandOption::NewWindow),
            }
        } else if has_option(CommandOption::ThisPc) {
            Self::NewWindow(vec![ox_core::location::PC_URI.to_owned()])
        } else if has_option(CommandOption::NewWindow) {
            Self::NewWindow(locations)
        } else if locations.is_empty() {
            Self::Activate
        } else {
            Self::Open(locations)
        };
        Ok(request)
    }
}

/// Registers every option of [`CommandOption::ALL`] on `app`, and the
/// launcher's own options so `--help` lists them
/// ([`crate::update::LAUNCHER_OPTIONS`]).
pub(super) fn add_options(app: &impl IsA<gio::Application>) {
    let options = CommandOption::ALL.map(|option| (option.name(), option.description()));
    for (name, description) in options.into_iter().chain(crate::update::LAUNCHER_OPTIONS) {
        app.add_main_option(
            name,
            glib::Char::from(0),
            glib::OptionFlags::NONE,
            glib::OptionArg::None,
            description,
            None,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(options: &[CommandOption], locations: &[&str]) -> Result<CommandRequest, CommandLineError> {
        let locations = locations.iter().map(|location| (*location).to_owned()).collect();
        CommandRequest::from_options(|option| options.contains(&option), locations)
    }

    /// A command line and what it asks for.
    struct RequestCase {
        options: &'static [CommandOption],
        locations: &'static [&'static str],
        request: CommandRequest,
    }

    /// Ported from the branches of `command_line` in
    /// `v2.0.0:desktop/winspace.py`, in their order.
    ///
    /// parity: INT-004, INT-006
    #[test]
    fn each_option_asks_for_its_own_action() {
        const DOCUMENTS: &str = "file:///home/demo/Documents";
        let documents = DOCUMENTS;
        let cases = [
            RequestCase {
                options: &[CommandOption::Quit, CommandOption::NewWindow],
                locations: &[],
                request: CommandRequest::Quit,
            },
            RequestCase {
                options: &[CommandOption::FileManagerService],
                locations: &[],
                request: CommandRequest::FileManagerService,
            },
            RequestCase {
                options: &[CommandOption::Select],
                locations: &[DOCUMENTS],
                request: CommandRequest::Select(vec![documents.to_owned()]),
            },
            RequestCase {
                options: &[CommandOption::Windows],
                locations: &[],
                request: CommandRequest::Windows,
            },
            RequestCase {
                options: &[CommandOption::Settings],
                locations: &[],
                request: CommandRequest::Settings,
            },
            RequestCase {
                options: &[CommandOption::ThisPc],
                locations: &[],
                request: CommandRequest::NewWindow(vec![ox_core::location::PC_URI.to_owned()]),
            },
            RequestCase {
                options: &[CommandOption::NewWindow],
                locations: &[DOCUMENTS],
                request: CommandRequest::NewWindow(vec![documents.to_owned()]),
            },
            RequestCase {
                options: &[CommandOption::Split, CommandOption::NewWindow],
                locations: &[DOCUMENTS],
                request: CommandRequest::Split {
                    locations: vec![documents.to_owned()],
                    new_window: true,
                },
            },
            RequestCase {
                options: &[],
                locations: &[DOCUMENTS],
                request: CommandRequest::Open(vec![documents.to_owned()]),
            },
            RequestCase {
                options: &[CommandOption::SoftwareRendering],
                locations: &[],
                request: CommandRequest::Activate,
            },
        ];
        for case in cases {
            let parsed = request(case.options, case.locations).expect("a valid command line");
            assert_eq!(parsed, case.request, "{:?}", case.options);
        }
    }

    /// `--select` and plain locations inside the current user's `GVfs`
    /// FUSE export (in check.py's private runtime folder) open at the
    /// share's own location.
    ///
    /// parity: INT-004, INT-007, NET-026
    #[test]
    fn locations_in_the_users_fuse_export_open_at_their_share() {
        let root = gtk::glib::user_runtime_dir().join("gvfs");
        std::fs::create_dir_all(&root).expect("the private runtime folder takes the FUSE root");
        let saved = root.join("smb-share:server=fictional-nas,share=projects/Film/cut.mp4");
        let saved = ox_core::location::file_uri(&saved);
        let share = "smb://fictional-nas/projects/Film/cut.mp4".to_owned();

        let select = request(&[CommandOption::Select], &[saved.as_str()]).expect("a file");
        assert_eq!(select, CommandRequest::Select(vec![share.clone()]));
        let open = request(&[], &[saved.as_str()]).expect("a location");
        assert_eq!(open, CommandRequest::Open(vec![share]));
    }

    /// parity: INT-007
    #[test]
    fn select_needs_a_file() {
        let error = request(&[CommandOption::Select], &[]).expect_err("nothing to select");
        assert_eq!(error.to_string(), "--select needs a file path.");
    }

    /// `GApplication` conditionally retains the separator in its remaining
    /// arguments, so exercise its parser before resolving file locations.
    #[gtk::test]
    fn gapplication_keeps_option_like_operands_without_a_phantom_separator() {
        use std::cell::RefCell;
        use std::rc::Rc;

        let cases: &[(&[&str], &[&str])] = &[
            (&["--", "--quit"], &["--quit"]),
            (&["--", "example.txt", "--quit"], &["example.txt", "--quit"]),
            (&["example.txt", "--", "--quit"], &["example.txt", "--quit"]),
            (&["--", "--"], &["--"]),
            (&["--", "example.txt", "--"], &["example.txt", "--"]),
            (&["--", "example.txt"], &["example.txt"]),
            (
                &["example.txt", "--", "second.txt"],
                &["example.txt", "second.txt"],
            ),
        ];
        for &(operands, expected) in cases {
            let application = gio::Application::new(
                None,
                gio::ApplicationFlags::HANDLES_COMMAND_LINE | gio::ApplicationFlags::NON_UNIQUE,
            );
            add_options(&application);
            let received = Rc::new(RefCell::new(None));
            let answer = Rc::clone(&received);
            application.connect_command_line(move |_, command_line| {
                answer.replace(Some(CommandRequest::from_command_line(command_line)));
                glib::ExitCode::SUCCESS
            });
            let arguments: Vec<&str> = ["openxplorer", "--select"]
                .into_iter()
                .chain(operands.iter().copied())
                .collect();
            assert_eq!(application.run_with_args(&arguments), glib::ExitCode::SUCCESS);
            let expected = expected
                .iter()
                .map(|name| gio::File::for_commandline_arg(name).uri().to_string())
                .collect();
            assert_eq!(
                received.take().expect("the command line arrived").unwrap(),
                CommandRequest::Select(expected),
                "{arguments:?}"
            );
        }
    }

    #[gtk::test]
    fn virtual_places_open_from_the_command_line() {
        use std::cell::RefCell;
        use std::rc::Rc;

        for (arg, expected) in [
            ("trash:///", "trash:///"),
            ("trash:///old%20folder", "trash:///old%20folder"),
            ("recent:///", "recent:///"),
            ("network:///", "network:///"),
        ] {
            let application = gio::Application::new(
                None,
                gio::ApplicationFlags::HANDLES_COMMAND_LINE | gio::ApplicationFlags::NON_UNIQUE,
            );
            add_options(&application);
            let received = Rc::new(RefCell::new(None));
            let answer = Rc::clone(&received);
            application.connect_command_line(move |_, command_line| {
                answer.replace(Some(CommandRequest::from_command_line(command_line)));
                glib::ExitCode::SUCCESS
            });
            assert_eq!(
                application.run_with_args(&["openxplorer", arg]),
                glib::ExitCode::SUCCESS
            );
            assert_eq!(
                received.take().expect("the command line arrived").unwrap(),
                CommandRequest::Open(vec![expected.to_owned()]),
                "{arg}"
            );
        }

        let application = gio::Application::new(
            None,
            gio::ApplicationFlags::HANDLES_COMMAND_LINE | gio::ApplicationFlags::NON_UNIQUE,
        );
        add_options(&application);
        let received = Rc::new(RefCell::new(None));
        let answer = Rc::clone(&received);
        application.connect_command_line(move |_, command_line| {
            answer.replace(Some(CommandRequest::from_command_line(command_line)));
            glib::ExitCode::SUCCESS
        });
        assert_eq!(
            application.run_with_args(&["openxplorer", "trash://host/item"]),
            glib::ExitCode::SUCCESS
        );
        assert!(received.take().expect("the command line arrived").is_err());
    }

    #[test]
    fn the_options_include_the_this_pc_shortcut() {
        let names = CommandOption::ALL.map(CommandOption::name);
        assert_eq!(
            names,
            [
                "new-window",
                "this-pc",
                "windows",
                "settings",
                "select",
                "filemanager-service",
                "software-rendering",
                "quit",
                "split",
                "background",
            ]
        );
    }
}
