//! The Windows a session shows its programs, where the player overrides what
//! follows from the session's code page.

/// Player overrides; the default is Windows 10 in the code page's region.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Profile {
    /// The LCID of the user's region and interface language: formats, Geo,
    /// keyboard and, unless `time_zone` names one, the time zone. Wine reports
    /// one LCID for both, so they are one choice. None follows the system
    /// locale.
    pub region: Option<u32>,
    pub time_zone: Zone,
    pub windows: Windows,
    /// Whole days the guest's date is ahead of the host's.
    pub date_offset_days: i32,
    /// Variables set after the registry's; a value may name others as `%NAME%`.
    pub variables: Vec<(String, String)>,
}

/// Where a session's time zone comes from.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Zone {
    #[default]
    Region,
    Host,
    /// A key under the registry's `Time Zones`.
    Named(String),
}

/// The Windows version programs see.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Windows {
    Win98,
    Win2000,
    WinXp,
    Win7,
    #[default]
    Win10,
}

impl Windows {
    /// The name Wine's `Version` setting takes.
    pub fn wine_name(self) -> &'static str {
        match self {
            Self::Win98 => "win98",
            Self::Win2000 => "win2000",
            Self::WinXp => "winxp",
            Self::Win7 => "win7",
            Self::Win10 => "win10",
        }
    }

    /// Major and minor version and build, as Wine's `VersionData` lists them.
    pub fn version(self) -> (u32, u32, u32) {
        match self {
            Self::Win98 => (4, 10, 2222),
            Self::Win2000 => (5, 0, 2195),
            Self::WinXp => (5, 1, 2600),
            Self::Win7 => (6, 1, 7601),
            Self::Win10 => (10, 0, crate::kuser::BUILD_NUMBER),
        }
    }

    pub fn product_name(self) -> &'static str {
        match self {
            Self::Win98 => "Microsoft Windows 98",
            Self::Win2000 => "Microsoft Windows 2000",
            Self::WinXp => "Microsoft Windows XP",
            Self::Win7 => "Windows 7 Professional",
            Self::Win10 => "Windows 10 Pro",
        }
    }

    pub fn service_pack(self) -> Option<&'static str> {
        match self {
            Self::Win2000 => Some("Service Pack 4"),
            Self::WinXp => Some("Service Pack 3"),
            Self::Win7 => Some("Service Pack 1"),
            Self::Win98 | Self::Win10 => None,
        }
    }
}
