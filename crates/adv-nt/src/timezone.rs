//! The guest's time zone: the one the player chose, or the one of the
//! session's region when it is mapped (Tokyo for ja-JP, China for zh-CN,
//! Taipei for zh-TW). Otherwise it is the host's, as Wine's
//! `get_timezone_info` derives it.

use adv_machine::Env;

use crate::nls::Locale;
use crate::profile::Zone;
use crate::registry;
use crate::status::Error;

/// RTL_DYNAMIC_TIME_ZONE_INFORMATION, and the RTL_TIME_ZONE_INFORMATION that
/// begins it.
pub const DYNAMIC_SIZE: usize = 0x1b0;
pub const STATIC_SIZE: usize = 0xac;

const TIME_ZONES: &str =
    r"\Registry\Machine\Software\Microsoft\Windows NT\CurrentVersion\Time Zones";
const REG_SZ: u32 = 1;
const REG_BINARY: u32 = 3;
/// The registry's TZI value: three biases and two dates.
const TZI_SIZE: usize = 44;
/// The largest value `reg_query_value` reads.
const VALUE_LIMIT: usize = 244;

/// SYSTEMTIME.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
struct Date {
    year: u16,
    month: u16,
    day_of_week: u16,
    day: u16,
    hour: u16,
    minute: u16,
    second: u16,
    milliseconds: u16,
}

impl Date {
    fn parse(bytes: &[u8]) -> Date {
        let at = |index: usize| u16::from_le_bytes([bytes[2 * index], bytes[2 * index + 1]]);
        Date {
            year: at(0),
            month: at(1),
            day_of_week: at(2),
            day: at(3),
            hour: at(4),
            minute: at(5),
            second: at(6),
            milliseconds: at(7),
        }
    }

    fn encode(&self) -> [u8; 16] {
        let mut bytes = [0u8; 16];
        let fields = [
            self.year,
            self.month,
            self.day_of_week,
            self.day,
            self.hour,
            self.minute,
            self.second,
            self.milliseconds,
        ];
        for (index, field) in fields.into_iter().enumerate() {
            bytes[2 * index..2 * index + 2].copy_from_slice(&field.to_le_bytes());
        }
        bytes
    }

    /// A transition at `time`, in UTC.
    fn at(time: libc::time_t) -> Date {
        let tm = gmtime(time);
        Date {
            year: (tm.tm_year + 1900) as u16,
            month: (tm.tm_mon + 1) as u16,
            day_of_week: tm.tm_wday as u16,
            day: tm.tm_mday as u16,
            hour: tm.tm_hour as u16,
            minute: tm.tm_min as u16,
            second: tm.tm_sec as u16,
            milliseconds: 0,
        }
    }

    /// Seconds since 1970 of this change in `tm_year`, reading its fields as
    /// UTC. Without a year, `day` counts the weekday's occurrences in the
    /// month, and 5 is the last one.
    fn in_year(&self, tm_year: i32) -> libc::time_t {
        let at = |year: i32, day: i32| {
            // SAFETY: a zeroed tm is valid.
            let mut tm: libc::tm = unsafe { std::mem::zeroed() };
            tm.tm_year = year;
            tm.tm_mon = i32::from(self.month) - 1;
            tm.tm_mday = day;
            tm.tm_hour = i32::from(self.hour);
            tm.tm_min = i32::from(self.minute);
            tm.tm_sec = i32::from(self.second);
            // SAFETY: timegm normalizes a valid tm in place.
            unsafe { libc::timegm(&mut tm) }
        };
        if self.year != 0 {
            return at(i32::from(self.year) - 1900, i32::from(self.day));
        }
        let first = gmtime(at(tm_year, 1)).tm_wday;
        let day =
            1 + (i32::from(self.day_of_week) - first).rem_euclid(7) + 7 * (i32::from(self.day) - 1);
        let time = at(tm_year, day);
        if gmtime(time).tm_mon == i32::from(self.month) - 1 {
            time
        } else {
            at(tm_year, day - 7)
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct TimeZone {
    bias: i32,
    standard_name: Vec<u16>,
    plain_standard_name: Vec<u16>,
    standard_date: Date,
    standard_bias: i32,
    daylight_name: Vec<u16>,
    plain_daylight_name: Vec<u16>,
    daylight_date: Date,
    daylight_bias: i32,
    key_name: Vec<u16>,
}

#[derive(Clone, Copy)]
struct RegionalZone {
    key_name: &'static str,
    standard_name: &'static str,
    daylight_name: &'static str,
    /// UTC - Local in minutes, matching `TIME_ZONE_INFORMATION.Bias`.
    bias_minutes: i32,
}

fn regional_zone(locale: u32) -> Option<RegionalZone> {
    match locale {
        0x0411 => Some(RegionalZone {
            key_name: "Tokyo Standard Time",
            standard_name: "Tokyo Standard Time",
            daylight_name: "Tokyo Daylight Time",
            bias_minutes: -540,
        }),
        0x0804 => Some(RegionalZone {
            key_name: "China Standard Time",
            standard_name: "China Standard Time",
            daylight_name: "China Daylight Time",
            bias_minutes: -480,
        }),
        0x0404 => Some(RegionalZone {
            key_name: "Taipei Standard Time",
            standard_name: "Taipei Standard Time",
            daylight_name: "Taipei Daylight Time",
            bias_minutes: -480,
        }),
        _ => None,
    }
}

impl RegionalZone {
    fn fallback(&self) -> TimeZone {
        TimeZone {
            bias: self.bias_minutes,
            standard_name: self.standard_name.encode_utf16().collect(),
            plain_standard_name: self.standard_name.encode_utf16().collect(),
            standard_date: Date::default(),
            standard_bias: 0,
            daylight_name: self.daylight_name.encode_utf16().collect(),
            plain_daylight_name: self.daylight_name.encode_utf16().collect(),
            daylight_date: Date::default(),
            daylight_bias: -60,
            key_name: self.key_name.encode_utf16().collect(),
        }
    }
}

/// Fixed regional defaults for sessions without a time-zone registry.
pub fn regional_default(locale: u32) -> Option<TimeZone> {
    regional_zone(locale).map(|zone| zone.fallback())
}

impl TimeZone {
    /// Standard offset from UTC in minutes (`UTC - Local`).
    pub fn bias(&self) -> i32 {
        self.bias
    }

    /// Additional offset during standard time, in minutes.
    pub fn standard_bias(&self) -> i32 {
        self.standard_bias
    }

    /// Additional offset during daylight saving time, in minutes.
    pub fn daylight_bias(&self) -> i32 {
        self.daylight_bias
    }

    /// Registry key name under `Time Zones`.
    pub fn key_name(&self) -> String {
        String::from_utf16_lossy(&self.key_name)
    }

    /// Plain standard name (never an indirect `@dll,-id` MUI reference).
    pub fn plain_standard_name(&self) -> String {
        plain_name(
            &self.plain_standard_name,
            &self.standard_name,
            &self.key_name,
        )
    }

    /// Plain daylight name (never an indirect `@dll,-id` MUI reference).
    pub fn plain_daylight_name(&self) -> String {
        plain_name(
            &self.plain_daylight_name,
            &self.daylight_name,
            &self.key_name,
        )
    }

    /// Offset from UTC in minutes at `now`, daylight saving included.
    fn bias_at(&self, now: libc::time_t) -> i32 {
        let standard = self.bias + self.standard_bias;
        let daylight = self.bias + self.daylight_bias;
        if self.standard_date.month == 0 || self.daylight_date.month == 0 {
            return standard;
        }
        let year = gmtime(now - libc::time_t::from(standard) * 60).tm_year;
        // Each change happens at a local time of the offset it ends.
        let starts = self.daylight_date.in_year(year) + libc::time_t::from(standard) * 60;
        let ends = self.standard_date.in_year(year) + libc::time_t::from(daylight) * 60;
        let saving = if starts < ends {
            (starts..ends).contains(&now)
        } else {
            !(ends..starts).contains(&now)
        };
        if saving { daylight } else { standard }
    }

    /// RTL_DYNAMIC_TIME_ZONE_INFORMATION.
    pub fn encode(&self) -> [u8; DYNAMIC_SIZE] {
        let mut bytes = [0u8; DYNAMIC_SIZE];
        let mut text = |offset: usize, units: usize, text: &[u16]| {
            for (index, unit) in text.iter().take(units - 1).enumerate() {
                bytes[offset + 2 * index..offset + 2 * index + 2]
                    .copy_from_slice(&unit.to_le_bytes());
            }
        };
        text(0x04, 32, &self.standard_name);
        text(0x58, 32, &self.daylight_name);
        text(0xac, 128, &self.key_name);
        bytes[0x00..0x04].copy_from_slice(&self.bias.to_le_bytes());
        bytes[0x44..0x54].copy_from_slice(&self.standard_date.encode());
        bytes[0x54..0x58].copy_from_slice(&self.standard_bias.to_le_bytes());
        bytes[0x98..0xa8].copy_from_slice(&self.daylight_date.encode());
        bytes[0xa8..0xac].copy_from_slice(&self.daylight_bias.to_le_bytes());
        bytes
    }
}

/// The time zone last derived, valid while the locale, year and bias hold.
struct Cached {
    locale: Option<u32>,
    year: i32,
    bias: i32,
    zone: TimeZone,
}

/// What a process's time zone follows; without one, its [`Locale`].
enum Selection {
    Region(u32),
    Host,
    Zone(TimeZone),
}

/// Settles where the process's time zone comes from; a named zone is read
/// from the registry once, with this year's daylight saving rules.
pub fn select(env: &mut Env<'_>, zone: &Zone, region: u32) -> Result<(), Error> {
    let selection = match zone {
        Zone::Region => Selection::Region(region),
        Zone::Host => Selection::Host,
        Zone::Named(name) => {
            let year = gmtime(now(env)).tm_year + 1900;
            Selection::Zone(
                read_named_registry_entry(env, name, year)?
                    .ok_or_else(|| Error::Unsupported(format!("unknown time zone {name}")))?,
            )
        }
    };
    env.ext.insert(selection);
    Ok(())
}

/// The locale whose region the time zone follows, if it follows one.
fn followed(env: &Env<'_>) -> Option<u32> {
    match env.ext.try_get::<Selection>() {
        Some(Selection::Region(locale)) => Some(*locale),
        Some(_) => None,
        None => env.ext.try_get::<Locale>().map(|locale| locale.0),
    }
}

/// The guest's date in seconds since 1970 UTC.
fn now(env: &Env<'_>) -> libc::time_t {
    // SAFETY: time accepts a null pointer.
    let host = unsafe { libc::time(std::ptr::null_mut()) };
    host + (env.sys.clock.wall_offset_us / 1_000_000) as libc::time_t
}

/// The guest's current time zone: the chosen one, the region's for East
/// Asian regions, otherwise the host's.
pub fn current(env: &mut Env<'_>) -> Result<TimeZone, Error> {
    if let Some(Selection::Zone(zone)) = env.ext.try_get::<Selection>() {
        return Ok(zone.clone());
    }
    let locale = followed(env);
    let now = now(env);
    if let Some(regional) = locale.and_then(regional_zone) {
        let year = gmtime(now).tm_year;
        if let Some(cached) = env.ext.try_get::<Cached>()
            && cached.locale == locale
            && cached.year == year
            && cached.bias == regional.bias_minutes
        {
            return Ok(cached.zone.clone());
        }
        let zone = match read_named_registry_entry(env, regional.key_name, year + 1900)? {
            Some(entry) => entry,
            None => regional.fallback(),
        };
        env.ext.insert(Cached {
            locale,
            year,
            bias: regional.bias_minutes,
            zone: zone.clone(),
        });
        return Ok(zone);
    }

    let bias = ((mktime(&mut gmtime(now)) - now) / 60) as i32;
    let mut tm = localtime(now);
    if let Some(cached) = env.ext.try_get::<Cached>()
        && cached.locale == locale
        && cached.year == tm.tm_year
        && cached.bias == bias
    {
        return Ok(cached.zone.clone());
    }
    let name = short_name(&tm);
    let year = tm.tm_year;
    let mut zone = TimeZone {
        bias,
        ..Default::default()
    };

    tm.tm_isdst = 0;
    tm.tm_mday = 1;
    (
        tm.tm_mon, tm.tm_hour, tm.tm_min, tm.tm_sec, tm.tm_wday, tm.tm_yday,
    ) = (0, 0, 0, 0, 0, 0);
    let year_start = mktime(&mut tm);
    (tm.tm_mday, tm.tm_wday, tm.tm_yday) = (0, 0, 0);
    (tm.tm_mon, tm.tm_hour, tm.tm_min, tm.tm_sec) = (12, 23, 59, 59);
    let year_end = mktime(&mut tm);

    let (mut daylight, mut standard) = (0, 0);
    let (first, is_daylight) = find_dst_change(year_start, year_end);
    *if is_daylight {
        &mut daylight
    } else {
        &mut standard
    } = first;
    let (second, is_daylight) = find_dst_change(first, year_end);
    *if is_daylight {
        &mut daylight
    } else {
        &mut standard
    } = second;
    if daylight != standard && daylight != 0 && standard != 0 {
        let bias = libc::time_t::from(zone.bias) * 60;
        zone.daylight_bias = -60;
        zone.daylight_date = Date::at(daylight - bias);
        zone.standard_date = Date::at(standard - bias + 60 * 60);
    }

    find_registry_entry(env, &mut zone, &name, year + 1900)?;
    env.ext.insert(Cached {
        locale,
        year,
        bias,
        zone: zone.clone(),
    });
    Ok(zone)
}

/// The guest's current bias from UTC in seconds, daylight saving included,
/// as the server's `set_user_shared_data_time` computes it.
pub fn bias_now(env: &Env<'_>) -> libc::time_t {
    let now = now(env);
    if let Some(Selection::Zone(zone)) = env.ext.try_get::<Selection>() {
        return libc::time_t::from(zone.bias_at(now)) * 60;
    }
    if let Some(regional) = followed(env).and_then(regional_zone) {
        return libc::time_t::from(regional.bias_minutes) * 60;
    }
    let mut bias = mktime(&mut gmtime(now)) - now;
    if localtime(now).tm_isdst > 0 {
        bias -= 3600;
    }
    bias
}

/// Active bias from UTC in minutes (`UTC - Local`), daylight saving included.
pub fn active_bias_minutes(env: &Env<'_>) -> i32 {
    (bias_now(env) / 60) as i32
}

/// Reads the specific `Time Zones\<key_name>` entry when present.
fn read_named_registry_entry(
    env: &mut Env<'_>,
    key_name: &str,
    year: i32,
) -> Result<Option<TimeZone>, Error> {
    let zones = match registry::open_for_reading(env, 0, TIME_ZONES) {
        Ok(key) => key,
        Err(Error::Status(_)) => return Ok(None),
        Err(error) => return Err(error),
    };
    let subkey = match registry::open_for_reading(env, zones, key_name) {
        Ok(key) => key,
        Err(Error::Status(_)) => {
            crate::server::close(env, zones)?;
            return Ok(None);
        }
        Err(error) => {
            let _ = crate::server::close(env, zones);
            return Err(error);
        }
    };
    let entry = read_entry(env, subkey, key_name.encode_utf16().collect(), year);
    crate::server::close(env, subkey)?;
    crate::server::close(env, zones)?;
    entry
}

fn plain_name(explicit: &[u16], primary: &[u16], fallback: &[u16]) -> String {
    for candidate in [explicit, primary, fallback] {
        let text = String::from_utf16_lossy(candidate);
        if !text.is_empty() && !text.starts_with('@') {
            return text;
        }
    }
    String::new()
}

/// Names `zone` after the registry entry that matches it, if one does.
fn find_registry_entry(
    env: &mut Env<'_>,
    zone: &mut TimeZone,
    name: &str,
    year: i32,
) -> Result<(), Error> {
    let zones = match registry::open_for_reading(env, 0, TIME_ZONES) {
        Ok(key) => key,
        Err(Error::Status(_)) => return Ok(()),
        Err(error) => return Err(error),
    };
    let found = search(env, zones, zone, name, year);
    crate::server::close(env, zones)?;
    if let Some(entry) = found? {
        *zone = entry;
    }
    Ok(())
}

fn search(
    env: &mut Env<'_>,
    zones: u32,
    zone: &TimeZone,
    name: &str,
    year: i32,
) -> Result<Option<TimeZone>, Error> {
    let mut index = 0;
    while let Some(key_name) = registry::subkey(env, zones, index)? {
        index += 1;
        let subkey =
            match registry::open_for_reading(env, zones, &String::from_utf16_lossy(&key_name)) {
                Ok(key) => key,
                Err(Error::Status(_)) => continue,
                Err(error) => return Err(error),
            };
        let entry = read_entry(env, subkey, key_name, year);
        crate::server::close(env, subkey)?;
        if let Some(entry) = entry?
            && matches(zone, &entry)
            && matches_name(name, &entry)
        {
            return Ok(Some(entry));
        }
    }
    Ok(None)
}

/// A registry entry, as Wine's `find_reg_tz_info` reads it.
fn read_entry(
    env: &mut Env<'_>,
    key: u32,
    key_name: Vec<u16>,
    year: i32,
) -> Result<Option<TimeZone>, Error> {
    let read_str = |env: &mut Env<'_>, name: &str| -> Result<Option<Vec<u16>>, Error> {
        if let Some((REG_SZ, data)) = registry::value(env, key, name, VALUE_LIMIT)? {
            let units = data
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&pair| u16::from_le_bytes(pair))
                .take_while(|&unit| unit != 0)
                .collect();
            return Ok(Some(units));
        }
        Ok(None)
    };
    let plain_standard_name = read_str(env, "Std")?;
    let standard_name = match read_str(env, "MUI_Std")? {
        Some(mui) => mui,
        None => match plain_standard_name.clone() {
            Some(std) => std,
            None => return Ok(None),
        },
    };
    let plain_daylight_name = read_str(env, "Dlt")?;
    let daylight_name = match read_str(env, "MUI_Dlt")? {
        Some(mui) => mui,
        None => match plain_daylight_name.clone() {
            Some(dlt) => dlt,
            None => return Ok(None),
        },
    };
    // This year's entry under Dynamic DST comes first.
    let mut data = None;
    match registry::open_for_reading(env, key, "Dynamic DST") {
        Ok(dynamic) => {
            let value = registry::value(env, dynamic, &year.to_string(), VALUE_LIMIT);
            crate::server::close(env, dynamic)?;
            data = value?;
        }
        Err(Error::Status(_)) => {}
        Err(error) => return Err(error),
    }
    if !matches!(data, Some((REG_BINARY, _))) {
        data = registry::value(env, key, "TZI", VALUE_LIMIT)?;
    }
    let data = match data {
        Some((REG_BINARY, data)) => Some(data),
        _ => None,
    };
    let Some(mut data) = data else {
        return Ok(None);
    };
    data.resize(data.len().max(TZI_SIZE), 0);
    let long = |offset: usize| i32::from_le_bytes(data[offset..offset + 4].try_into().unwrap());
    Ok(Some(TimeZone {
        bias: long(0),
        standard_name,
        plain_standard_name: plain_standard_name.unwrap_or_default(),
        standard_date: Date::parse(&data[12..28]),
        standard_bias: long(4),
        daylight_name,
        plain_daylight_name: plain_daylight_name.unwrap_or_default(),
        daylight_date: Date::parse(&data[28..44]),
        daylight_bias: long(8),
        key_name,
    }))
}

fn matches(zone: &TimeZone, entry: &TimeZone) -> bool {
    zone.bias == entry.bias
        && matches_date(&zone.standard_date, &entry.standard_date)
        && matches_date(&zone.daylight_date, &entry.daylight_date)
}

fn matches_date(date: &Date, entry: &Date) -> bool {
    if date.month != entry.month {
        return false;
    }
    if date.month == 0 {
        // No transitions.
        return true;
    }
    let day = if entry.year == 0 {
        // The entry names the nth weekday of the month.
        weekday_to_day(
            i32::from(date.year) - 1900,
            i32::from(entry.day),
            i32::from(entry.month) - 1,
            i32::from(entry.day_of_week),
        ) as u16
    } else {
        entry.day
    };
    // 23:59:59.999 matches midnight of the following day.
    if entry.year == 0
        && (entry.hour, entry.minute, entry.second, entry.milliseconds) == (23, 59, 59, 999)
    {
        return date.day == day + 1
            && (date.hour, date.minute, date.second, date.milliseconds) == (0, 0, 0, 0);
    }
    date.day == day
        && (date.hour, date.minute, date.second, date.milliseconds)
            == (entry.hour, entry.minute, entry.second, entry.milliseconds)
}

/// Zones without daylight saving that share a bias, told apart by the
/// host's abbreviation and their bias in the past.
fn matches_name(name: &str, entry: &TimeZone) -> bool {
    const ZONES: &[(&str, &str, libc::time_t, i32)] = &[
        // 2016-01-01 00:00:00 UTC.
        ("North Korea Standard Time", "KST", 1_451_606_400, -510),
        ("Korea Standard Time", "KST", 1_451_606_400, -540),
        ("Tokyo Standard Time", "JST", 0, 0),
        // YAKST until tzdata 2016f.
        ("Yakutsk Standard Time", "+09", 0, 0),
    ];
    if entry.daylight_date.month != 0 {
        return true;
    }
    let key = String::from_utf16_lossy(&entry.key_name);
    match ZONES.iter().find(|zone| zone.0 == key) {
        Some(&(_, short, past, past_bias)) => {
            short == name
                && (past == 0 || (mktime(&mut gmtime(past)) - past) / 60 == past_bias.into())
        }
        None => true,
    }
}

/// The day of the month of the `day`th (5 = last) `day_of_week` of
/// `month`, in C library terms.
fn weekday_to_day(year: i32, day: i32, month: i32, day_of_week: i32) -> i32 {
    // SAFETY: an all-zero tm is a valid value.
    let mut date: libc::tm = unsafe { std::mem::zeroed() };
    date.tm_year = year;
    date.tm_mon = month;
    date.tm_mday = -1;
    date.tm_wday = -1;
    loop {
        date.tm_mday += 1;
        mktime(&mut date);
        if date.tm_wday == day_of_week && date.tm_mon == month {
            break;
        }
    }
    let mut result = date.tm_mday;
    let mut nth = 1;
    while nth < day {
        date.tm_mday += 7;
        let tm = localtime(mktime(&mut date));
        if tm.tm_mon != month {
            break;
        }
        result = tm.tm_mday;
        nth += 1;
    }
    result
}

/// The first time in `start..=end` whose daylight saving differs from that
/// of `start`, and whether it is daylight saving time.
fn find_dst_change(start: libc::time_t, end: libc::time_t) -> (libc::time_t, bool) {
    let target = i32::from(localtime(start).tm_isdst == 0);
    let (mut low, mut high) = (start, end);
    while low <= high {
        let middle = low + (high - low) / 2;
        if localtime(middle).tm_isdst != target {
            low = middle + 1;
        } else {
            high = middle - 1;
        }
    }
    (low, target != 0)
}

fn short_name(tm: &libc::tm) -> String {
    let mut buffer = [0u8; 16];
    // SAFETY: the format is NUL-terminated and the buffer's size is given.
    let length =
        unsafe { libc::strftime(buffer.as_mut_ptr().cast(), buffer.len(), c"%Z".as_ptr(), tm) };
    String::from_utf8_lossy(&buffer[..length]).into_owned()
}

fn localtime(time: libc::time_t) -> libc::tm {
    // SAFETY: localtime_r fills the zeroed tm it is given.
    unsafe {
        let mut tm = std::mem::zeroed();
        libc::localtime_r(&time, &mut tm);
        tm
    }
}

fn gmtime(time: libc::time_t) -> libc::tm {
    // SAFETY: gmtime_r fills the zeroed tm it is given.
    unsafe {
        let mut tm = std::mem::zeroed();
        libc::gmtime_r(&time, &mut tm);
        tm
    }
}

fn mktime(tm: &mut libc::tm) -> libc::time_t {
    // SAFETY: a valid tm, which mktime normalizes in place.
    unsafe { libc::mktime(tm) }
}

#[cfg(test)]
mod tests {
    use super::*;

    // spec: WINE-SES-5
    #[test]
    fn regional_locales_map_to_their_windows_time_zones() {
        let cases = [
            (0x0411, "Tokyo Standard Time", -540),
            (0x0804, "China Standard Time", -480),
            (0x0404, "Taipei Standard Time", -480),
        ];
        for (lcid, key_name, bias) in cases {
            let zone = regional_zone(lcid).expect("mapped regional zone");
            assert_eq!(zone.key_name, key_name);
            assert_eq!(zone.bias_minutes, bias);
        }
        assert!(regional_zone(0x0409).is_none());
    }

    // spec: WINE-SES-5
    #[test]
    fn chosen_zones_observe_their_daylight_saving_changes() {
        let rule = |month, day, hour| Date {
            month,
            day,
            hour,
            ..Date::default()
        };
        // 2026: New York changes on March 8 and November 1 at 2:00 local.
        let eastern = TimeZone {
            bias: 300,
            daylight_bias: -60,
            daylight_date: rule(3, 2, 2),
            standard_date: rule(11, 1, 2),
            ..TimeZone::default()
        };
        for (now, bias) in [
            (1_772_953_199, 300),
            (1_772_953_200, 240),
            (1_793_512_799, 240),
            (1_793_512_800, 300),
        ] {
            assert_eq!(eastern.bias_at(now), bias, "New York at {now}");
        }
        // Sydney saves across the new year, from October 4 to April 5.
        let sydney = TimeZone {
            bias: -600,
            daylight_bias: -60,
            daylight_date: rule(10, 1, 2),
            standard_date: rule(4, 1, 3),
            ..TimeZone::default()
        };
        for (now, bias) in [
            (1_767_225_600, -660),
            (1_775_318_399, -660),
            (1_775_318_400, -600),
            (1_791_043_199, -600),
            (1_791_043_200, -660),
        ] {
            assert_eq!(sydney.bias_at(now), bias, "Sydney at {now}");
        }
        // London's changes fall on the last Sundays, March 29 and October 25.
        let london = TimeZone {
            daylight_bias: -60,
            daylight_date: rule(3, 5, 1),
            standard_date: rule(10, 5, 2),
            ..TimeZone::default()
        };
        for (now, bias) in [
            (1_774_745_999, 0),
            (1_774_746_000, -60),
            (1_792_889_999, -60),
            (1_792_890_000, 0),
        ] {
            assert_eq!(london.bias_at(now), bias, "London at {now}");
        }
        assert_eq!(
            TimeZone {
                bias: -540,
                ..TimeZone::default()
            }
            .bias_at(0),
            -540
        );
    }

    #[test]
    fn plain_name_prefers_explicit_std_or_dlt_over_mui_and_key_name() {
        let mui: Vec<u16> = "@tzres.dll,-161".encode_utf16().collect();
        let dlt: Vec<u16> = "China Daylight Time".encode_utf16().collect();
        let key: Vec<u16> = "China Standard Time".encode_utf16().collect();
        assert_eq!(plain_name(&dlt, &mui, &key), "China Daylight Time");
        assert_eq!(plain_name(&[], &mui, &key), "China Standard Time");
        assert_eq!(plain_name(&[], &dlt, &key), "China Daylight Time");
    }
}
