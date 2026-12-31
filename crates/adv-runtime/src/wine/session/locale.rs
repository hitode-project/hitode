//! Session-scoped Windows regional state and version synchronized into the
//! shared prefix.
//!
//! Wine's `kernelbase!init_locale` refreshes `HKCU\Control Panel\International`,
//! `Geo` and `Nls\Codepage` whenever `LocaleName` changes, while `win32u` only
//! updates `HKCU\Keyboard Layout\Preload` once GUI modules initialize. This
//! module keeps the machine-wide NLS, `TimeZoneInformation` and user keyboard
//! preload registry keys aligned with the session's locale before guest code
//! runs, forces `init_locale` to refresh drifted `International`/`Geo` entries,
//! and restores pre-session values through a direct server connection on
//! teardown so cleanup holds even when the last guest thread already exited.
//!
//! The version an older Windows reports has two parts. Wine's ntdll reads the
//! one its APIs return from `AppDefaults\<image>`, whose key is volatile, so a
//! run cut short leaves nothing behind. The values programs read themselves
//! are in persistent keys. Every session writes the ones that differ, so what
//! such a run left there never reaches a game.
use super::*;
use adv_nt::profile::{Profile, Windows};

const NLS_LANGUAGE_KEY: &str = r"\Registry\Machine\System\CurrentControlSet\Control\Nls\Language";
const NLS_LOCALE_KEY: &str = r"\Registry\Machine\System\CurrentControlSet\Control\Nls\Locale";
const NLS_CODEPAGE_KEY: &str = r"\Registry\Machine\System\CurrentControlSet\Control\Nls\Codepage";
const TIME_ZONE_INFO_KEY: &str =
    r"\Registry\Machine\System\CurrentControlSet\Control\TimeZoneInformation";

const NT_VERSION_KEY: &str = r"\Registry\Machine\Software\Microsoft\Windows NT\CurrentVersion";
const VERSION_KEY: &str = r"\Registry\Machine\Software\Microsoft\Windows\CurrentVersion";
/// Those of 32-bit programs.
const NT_VERSION_KEY32: &str =
    r"\Registry\Machine\Software\Wow6432Node\Microsoft\Windows NT\CurrentVersion";
const VERSION_KEY32: &str =
    r"\Registry\Machine\Software\Wow6432Node\Microsoft\Windows\CurrentVersion";

const REG_SZ: i32 = 1;
const REG_DWORD: i32 = 4;

/// Regional Windows defaults associated with a session LCID.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct RegionalProfile {
    pub locale: u32,
    pub acp: u32,
    pub oemcp: u32,
    pub maccp: u32,
    pub lang_hex: &'static str,
    pub locale_hex: &'static str,
    pub geo_nation: &'static str,
    pub geo_name: &'static str,
}

impl RegionalProfile {
    pub(super) fn from_locale(locale: u32) -> Self {
        match locale {
            0x0411 => Self {
                locale: 0x0411,
                acp: 932,
                oemcp: 932,
                maccp: 10001,
                lang_hex: "0411",
                locale_hex: "00000411",
                geo_nation: "122",
                geo_name: "JP",
            },
            0x0804 => Self {
                locale: 0x0804,
                acp: 936,
                oemcp: 936,
                maccp: 10008,
                lang_hex: "0804",
                locale_hex: "00000804",
                geo_nation: "45",
                geo_name: "CN",
            },
            0x0404 => Self {
                locale: 0x0404,
                acp: 950,
                oemcp: 950,
                maccp: 10002,
                lang_hex: "0404",
                locale_hex: "00000404",
                geo_nation: "237",
                geo_name: "TW",
            },
            _ => Self {
                locale: 0x0409,
                acp: 1252,
                oemcp: 437,
                maccp: 10000,
                lang_hex: "0409",
                locale_hex: "00000409",
                geo_nation: "244",
                geo_name: "US",
            },
        }
    }
}

pub(super) struct SavedSetting {
    pub key: String,
    pub name: String,
    pub value: Option<(u32, Vec<u8>)>,
}

/// Per-session registry overrides, restored when the session drops.
pub(super) struct SystemState {
    system: RegionalProfile,
    /// The user's region and interface language.
    region: RegionalProfile,
    windows: Windows,
    pub(super) saved: Vec<SavedSetting>,
}

impl SystemState {
    pub(super) fn new(locale: u32, profile: &Profile) -> Self {
        Self {
            system: RegionalProfile::from_locale(locale),
            region: RegionalProfile::from_locale(profile.region.unwrap_or(locale)),
            windows: profile.windows,
            saved: Vec::new(),
        }
    }

    pub(super) fn apply(&mut self, machine: &mut Machine<Cpu>) -> Result<(), String> {
        machine
            .visit_context(None, |env| self.apply_caller(env))
            .map_err(|e| e.to_string())?
    }

    pub(super) fn apply_caller(
        &mut self,
        env: &mut impl adv_nt::host::Caller,
    ) -> Result<(), String> {
        let (profile, region) = (self.system, self.region);
        let windows = self.windows;
        let saved = &mut self.saved;
        (|| {
            set_string(env, saved, NLS_LANGUAGE_KEY, "Default", region.lang_hex)?;
            set_string(
                env,
                saved,
                NLS_LANGUAGE_KEY,
                "InstallLanguage",
                region.lang_hex,
            )?;
            set_string(env, saved, NLS_LOCALE_KEY, "", profile.locale_hex)?;
            set_string(
                env,
                saved,
                NLS_CODEPAGE_KEY,
                "ACP",
                &profile.acp.to_string(),
            )?;
            set_string(
                env,
                saved,
                NLS_CODEPAGE_KEY,
                "OEMCP",
                &profile.oemcp.to_string(),
            )?;
            set_string(
                env,
                saved,
                NLS_CODEPAGE_KEY,
                "MACCP",
                &profile.maccp.to_string(),
            )?;

            let zone = adv_nt::timezone::current(env)?;
            let active_bias = adv_nt::timezone::active_bias_minutes(env);
            set_dword(env, saved, TIME_ZONE_INFO_KEY, "Bias", zone.bias())?;
            set_dword(
                env,
                saved,
                TIME_ZONE_INFO_KEY,
                "ActiveTimeBias",
                active_bias,
            )?;
            set_dword(
                env,
                saved,
                TIME_ZONE_INFO_KEY,
                "StandardBias",
                zone.standard_bias(),
            )?;
            set_dword(
                env,
                saved,
                TIME_ZONE_INFO_KEY,
                "DaylightBias",
                zone.daylight_bias(),
            )?;
            let key_name = zone.key_name();
            if !key_name.is_empty() {
                set_string(env, saved, TIME_ZONE_INFO_KEY, "TimeZoneKeyName", &key_name)?;
            }
            let standard_name = zone.plain_standard_name();
            if !standard_name.is_empty() {
                set_string(
                    env,
                    saved,
                    TIME_ZONE_INFO_KEY,
                    "StandardName",
                    &standard_name,
                )?;
            }
            let daylight_name = zone.plain_daylight_name();
            if !daylight_name.is_empty() {
                set_string(
                    env,
                    saved,
                    TIME_ZONE_INFO_KEY,
                    "DaylightName",
                    &daylight_name,
                )?;
            }

            set_version(env, saved, windows)?;

            let user = adv_nt::environment::user_key(env)?;
            let preload_key = format!(r"{user}\Keyboard Layout\Preload");
            set_string(env, saved, &preload_key, "1", region.locale_hex)?;

            // If International\Locale or Geo\Nation / Geo\Name drifted
            // under a reused LocaleName, clear LocaleName so Wine's
            // kernelbase!init_locale refreshes International and Geo
            // cleanly from locale.nls.
            let intl_key = format!(r"{user}\Control Panel\International");
            let geo_key = format!(r"{intl_key}\Geo");
            let locale_ok = matches_reg_sz(env, &intl_key, "Locale", region.locale_hex)?;
            let nation_ok = matches_reg_sz(env, &geo_key, "Nation", region.geo_nation)?;
            let name_ok = matches_reg_sz(env, &geo_key, "Name", region.geo_name)?;
            if !locale_ok || !nation_ok || !name_ok {
                match adv_nt::registry::delete_platform_value(env, &intl_key, "LocaleName") {
                    Ok(())
                    | Err(adv_nt::status::Error::Status(
                        adv_nt::status::OBJECT_NAME_NOT_FOUND
                        | adv_nt::status::OBJECT_PATH_NOT_FOUND,
                    )) => {}
                    Err(error) => return Err(error),
                }
            }
            Ok::<_, adv_nt::status::Error>(())
        })()
        .map_err(|e| format!("regional state: {e:?}"))
    }

    /// Gives a process about to start the session's Windows version, which
    /// its ntdll reads by the name of `image`.
    pub(super) fn apply_process(
        &mut self,
        machine: &mut Machine<Cpu>,
        image: &str,
    ) -> Result<(), String> {
        if self.windows == Windows::default() {
            return Ok(());
        }
        machine
            .visit_context(None, |env| self.apply_process_caller(env, image))
            .map_err(|e| e.to_string())?
    }

    pub(super) fn apply_process_caller(
        &mut self,
        env: &mut impl adv_nt::host::Caller,
        image: &str,
    ) -> Result<(), String> {
        if self.windows == Windows::default() {
            return Ok(());
        }
        let name = image.rsplit(['\\', '/']).next().unwrap_or(image);
        let (windows, saved) = (self.windows, &mut self.saved);
        (|| {
            let user = adv_nt::environment::user_key(env)?;
            let key = format!(r"{user}\Software\Wine\AppDefaults\{name}");
            set_string(env, saved, &key, "Version", windows.wine_name())
        })()
        .map_err(|e| format!("Windows version: {e:?}"))
    }

    pub(super) fn restore(
        &mut self,
        shared: &Shared,
        clock: &mut adv_machine::Clock,
    ) -> Result<(), String> {
        if self.saved.is_empty() {
            return Ok(());
        }
        let socket = shared
            .driver
            .borrow()
            .server
            .socket_dir()
            .ok_or_else(|| "restore regional state: the server has no socket".to_owned())?;
        let time = Time::now(clock);
        let mut progress = shared.process();
        let (mut connection, _) = adv_nt::server::Connection::connect(&socket, &mut progress, time)
            .map_err(|e| format!("restore regional state connection: {e}"))?;
        let mut client = adv_nt::registry::Client::new(&mut connection, &mut progress, time);
        for SavedSetting { key, name, value } in self.saved.drain(..).rev() {
            match value {
                Some((kind, bytes)) => client
                    .set_value(&key, &name, kind as i32, &bytes)
                    .map_err(|e| format!("restore regional state {key}\\{name}: {e:?}"))?,
                None => {
                    client
                        .delete_value(&key, &name)
                        .map_err(|e| format!("restore regional state {key}\\{name}: {e:?}"))?;
                }
            }
        }
        Ok(())
    }
}

/// Writes the version values programs read themselves, where they differ.
fn set_version(
    env: &mut impl adv_nt::host::Caller,
    saved: &mut Vec<SavedSetting>,
    windows: Windows,
) -> Result<(), adv_nt::status::Error> {
    let (major, minor, build) = windows.version();
    let nt = windows != Windows::Win98;
    let modern = major >= 10;
    let text = |value: String| Some((REG_SZ, utf16(&value)));
    let number = |value: u32| Some((REG_DWORD, value.to_le_bytes().to_vec()));
    // Windows 10 still names itself 6.3 here.
    let version = if modern { (6, 3) } else { (major, minor) };
    let build = build.to_string();
    let values = [
        (
            NT_VERSION_KEY,
            "CurrentVersion",
            nt.then(|| format!("{}.{}", version.0, version.1))
                .and_then(text),
        ),
        (
            NT_VERSION_KEY,
            "CurrentBuild",
            nt.then(|| build.clone()).and_then(text),
        ),
        (
            NT_VERSION_KEY,
            "CurrentBuildNumber",
            nt.then(|| build.clone()).and_then(text),
        ),
        (
            NT_VERSION_KEY,
            "ProductName",
            nt.then(|| windows.product_name().to_owned()).and_then(text),
        ),
        (
            NT_VERSION_KEY,
            "CSDVersion",
            windows.service_pack().map(str::to_owned).and_then(text),
        ),
        (
            NT_VERSION_KEY,
            "CurrentMajorVersionNumber",
            modern.then_some(major).and_then(number),
        ),
        (
            NT_VERSION_KEY,
            "CurrentMinorVersionNumber",
            modern.then_some(minor).and_then(number),
        ),
        (
            VERSION_KEY,
            "VersionNumber",
            (!nt)
                .then(|| format!("{major}.{minor}.{build}"))
                .and_then(text),
        ),
        (
            VERSION_KEY,
            "ProductName",
            (!nt)
                .then(|| windows.product_name().to_owned())
                .and_then(text),
        ),
    ];
    let narrow = values.clone().map(|(key, name, value)| {
        let key = if key == NT_VERSION_KEY {
            NT_VERSION_KEY32
        } else {
            VERSION_KEY32
        };
        (key, name, value)
    });
    for (key, name, value) in values.into_iter().chain(narrow) {
        let present = adv_nt::registry::platform_value(env, key, name)?;
        let same = match (&present, &value) {
            (Some((kind, data)), Some((wanted, bytes))) => *kind as i32 == *wanted && data == bytes,
            (None, None) => true,
            _ => false,
        };
        if same {
            continue;
        }
        saved.push(SavedSetting {
            key: key.into(),
            name: name.into(),
            value: present,
        });
        match value {
            Some((kind, bytes)) => {
                adv_nt::registry::set_volatile_value(env, key, name, kind, &bytes)?
            }
            None => adv_nt::registry::delete_platform_value(env, key, name)?,
        }
    }
    Ok(())
}

fn utf16(text: &str) -> Vec<u8> {
    text.encode_utf16()
        .chain([0])
        .flat_map(u16::to_le_bytes)
        .collect()
}

fn set_string(
    env: &mut impl adv_nt::host::Caller,
    saved: &mut Vec<SavedSetting>,
    key: &str,
    name: &str,
    value: &str,
) -> Result<(), adv_nt::status::Error> {
    saved.push(SavedSetting {
        key: key.into(),
        name: name.into(),
        value: adv_nt::registry::platform_value(env, key, name)?,
    });
    adv_nt::registry::set_volatile_string(env, key, name, value)
}

fn set_dword(
    env: &mut impl adv_nt::host::Caller,
    saved: &mut Vec<SavedSetting>,
    key: &str,
    name: &str,
    value: i32,
) -> Result<(), adv_nt::status::Error> {
    saved.push(SavedSetting {
        key: key.into(),
        name: name.into(),
        value: adv_nt::registry::platform_value(env, key, name)?,
    });
    adv_nt::registry::set_volatile_value(env, key, name, REG_DWORD, &(value as u32).to_le_bytes())
}

fn matches_reg_sz(
    env: &mut impl adv_nt::host::Caller,
    key: &str,
    name: &str,
    expected: &str,
) -> Result<bool, adv_nt::status::Error> {
    let Some((1, data)) = adv_nt::registry::platform_value(env, key, name)? else {
        return Ok(false);
    };
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .take_while(|&unit| unit != 0)
        .collect();
    Ok(String::from_utf16_lossy(&units).eq_ignore_ascii_case(expected))
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-5
    #[test]
    fn regional_profiles_match_windows_code_pages_and_geo_ids() {
        let jp = RegionalProfile::from_locale(0x0411);
        assert_eq!((jp.acp, jp.oemcp, jp.maccp), (932, 932, 10001));
        assert_eq!((jp.lang_hex, jp.locale_hex), ("0411", "00000411"));
        assert_eq!((jp.geo_nation, jp.geo_name), ("122", "JP"));

        let cn = RegionalProfile::from_locale(0x0804);
        assert_eq!((cn.acp, cn.oemcp, cn.maccp), (936, 936, 10008));
        assert_eq!((cn.lang_hex, cn.locale_hex), ("0804", "00000804"));
        assert_eq!((cn.geo_nation, cn.geo_name), ("45", "CN"));

        let tw = RegionalProfile::from_locale(0x0404);
        assert_eq!((tw.acp, tw.oemcp, tw.maccp), (950, 950, 10002));
        assert_eq!((tw.lang_hex, tw.locale_hex), ("0404", "00000404"));
        assert_eq!((tw.geo_nation, tw.geo_name), ("237", "TW"));

        let us = RegionalProfile::from_locale(0x0409);
        assert_eq!((us.acp, us.oemcp, us.maccp), (1252, 437, 10000));
        assert_eq!((us.geo_nation, us.geo_name), ("244", "US"));
    }
}
