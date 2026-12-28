//! Sun position and sun times: a line-for-line port of the sun part of SunCalc 1.9.0 (the library the TypeScript
//! implementation uses), so twilight boundaries and altitudes match it exactly.

use crate::js;
use jiff::Timestamp;

const PI: f64 = std::f64::consts::PI;
const RAD: f64 = PI / 180.0;
const DAY_MS: f64 = 1000.0 * 60.0 * 60.0 * 24.0;
const J1970: f64 = 2_440_588.0;
const J2000: f64 = 2_451_545.0;
const E: f64 = RAD * 23.4397; // obliquity of the Earth
const J0: f64 = 0.0009;

fn to_julian(ms: i64) -> f64 {
    ms as f64 / DAY_MS - 0.5 + J1970
}
fn from_julian(j: f64) -> Option<i64> {
    js::time_clip((j + 0.5 - J1970) * DAY_MS)
}
fn to_days(ms: i64) -> f64 {
    to_julian(ms) - J2000
}

fn right_ascension(l: f64, b: f64) -> f64 {
    js::atan2(
        js::sin(l) * js::cos(E) - js::tan(b) * js::sin(E),
        js::cos(l),
    )
}
fn declination(l: f64, b: f64) -> f64 {
    js::asin(js::sin(b) * js::cos(E) + js::cos(b) * js::sin(E) * js::sin(l))
}
fn azimuth(h: f64, phi: f64, dec: f64) -> f64 {
    js::atan2(
        js::sin(h),
        js::cos(h) * js::sin(phi) - js::tan(dec) * js::cos(phi),
    )
}
fn altitude(h: f64, phi: f64, dec: f64) -> f64 {
    js::asin(js::sin(phi) * js::sin(dec) + js::cos(phi) * js::cos(dec) * js::cos(h))
}
fn sidereal_time(d: f64, lw: f64) -> f64 {
    RAD * (280.16 + 360.985_623_5 * d) - lw
}
fn solar_mean_anomaly(d: f64) -> f64 {
    RAD * (357.5291 + 0.985_600_28 * d)
}
fn ecliptic_longitude(m: f64) -> f64 {
    let c = RAD * (1.9148 * js::sin(m) + 0.02 * js::sin(2.0 * m) + 0.0003 * js::sin(3.0 * m));
    let p = RAD * 102.9372;
    m + c + p + PI
}

/// Sun position in radians, as returned by `SunCalc.getPosition`.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SunPosition {
    pub azimuth: f64,
    pub altitude: f64,
}

/// `SunCalc.getPosition(date, lat, lng)`.
pub fn get_position(time: Timestamp, lat: f64, lng: f64) -> SunPosition {
    position_ms(time.as_millisecond(), lat, lng)
}

pub(crate) fn position_ms(ms: i64, lat: f64, lng: f64) -> SunPosition {
    let lw = RAD * -lng;
    let phi = RAD * lat;
    let d = to_days(ms);
    let m = solar_mean_anomaly(d);
    let l = ecliptic_longitude(m);
    let dec = declination(l, 0.0);
    let ra = right_ascension(l, 0.0);
    let h = sidereal_time(d, lw) - ra;
    SunPosition {
        azimuth: azimuth(h, phi, dec),
        altitude: altitude(h, phi, dec),
    }
}

/// Names of the sun times, in the order SunCalc produces them.
pub const SUN_TIME_KEYS: [&str; 14] = [
    "solarNoon",
    "nadir",
    "sunrise",
    "sunset",
    "sunriseEnd",
    "sunsetStart",
    "dawn",
    "dusk",
    "nauticalDawn",
    "nauticalDusk",
    "nightEnd",
    "night",
    "goldenHourEnd",
    "goldenHour",
];

/// Result of `SunCalc.getTimes`. `None` stands for an Invalid Date (the sun never reaches that altitude that day).
/// Values are whole milliseconds, as in JavaScript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SunTimes {
    pub solar_noon: Option<Timestamp>,
    pub nadir: Option<Timestamp>,
    pub sunrise: Option<Timestamp>,
    pub sunset: Option<Timestamp>,
    pub sunrise_end: Option<Timestamp>,
    pub sunset_start: Option<Timestamp>,
    pub dawn: Option<Timestamp>,
    pub dusk: Option<Timestamp>,
    pub nautical_dawn: Option<Timestamp>,
    pub nautical_dusk: Option<Timestamp>,
    pub night_end: Option<Timestamp>,
    pub night: Option<Timestamp>,
    pub golden_hour_end: Option<Timestamp>,
    pub golden_hour: Option<Timestamp>,
}

impl SunTimes {
    /// Look up a time by its SunCalc name (e.g. `"nightEnd"`).
    pub fn get(&self, key: &str) -> Option<Timestamp> {
        match key {
            "solarNoon" => self.solar_noon,
            "nadir" => self.nadir,
            "sunrise" => self.sunrise,
            "sunset" => self.sunset,
            "sunriseEnd" => self.sunrise_end,
            "sunsetStart" => self.sunset_start,
            "dawn" => self.dawn,
            "dusk" => self.dusk,
            "nauticalDawn" => self.nautical_dawn,
            "nauticalDusk" => self.nautical_dusk,
            "nightEnd" => self.night_end,
            "night" => self.night,
            "goldenHourEnd" => self.golden_hour_end,
            "goldenHour" => self.golden_hour,
            _ => None,
        }
    }

    pub(crate) fn ms(&self, key: &str) -> Option<i64> {
        self.get(key).map(|t| t.as_millisecond())
    }

    /// All times with their SunCalc names, in SunCalc's order.
    pub fn entries(&self) -> Vec<(&'static str, Option<Timestamp>)> {
        SUN_TIME_KEYS.iter().map(|k| (*k, self.get(k))).collect()
    }
}

fn ts(ms: Option<i64>) -> Option<Timestamp> {
    ms.and_then(|ms| Timestamp::from_millisecond(ms).ok())
}

/// SunCalc's integer Julian solar cycle for a timestamp and longitude.
/// Two timestamps with the same cycle at the same location produce identical [`SunTimes`].
pub(crate) fn solar_cycle(ms: i64, lng: f64) -> i64 {
    let lw = RAD * -lng;
    let d = to_days(ms);
    js::round(d - J0 - lw / (2.0 * PI)) as i64
}

/// `SunCalc.getTimes(date, lat, lng)` (observer height 0).
pub fn get_times(time: Timestamp, lat: f64, lng: f64) -> SunTimes {
    let lw = RAD * -lng;
    let phi = RAD * lat;
    let dh = 0.0; // observerAngle(0)
    let d = to_days(time.as_millisecond());
    let n = js::round(d - J0 - lw / (2.0 * PI));
    let ds = J0 + (0.0 + lw) / (2.0 * PI) + n;
    let m = solar_mean_anomaly(ds);
    let l = ecliptic_longitude(m);
    let dec = declination(l, 0.0);
    let j_noon = J2000 + ds + 0.0053 * js::sin(m) - 0.0069 * js::sin(2.0 * l);

    let rise_set = |angle: f64| {
        let h0 = (angle + dh) * RAD;
        let w =
            js::acos((js::sin(h0) - js::sin(phi) * js::sin(dec)) / (js::cos(phi) * js::cos(dec)));
        let a = J0 + (w + lw) / (2.0 * PI) + n;
        let j_set = J2000 + a + 0.0053 * js::sin(m) - 0.0069 * js::sin(2.0 * l);
        let j_rise = j_noon - (j_set - j_noon);
        (ts(from_julian(j_rise)), ts(from_julian(j_set)))
    };

    let (sunrise, sunset) = rise_set(-0.833);
    let (sunrise_end, sunset_start) = rise_set(-0.3);
    let (dawn, dusk) = rise_set(-6.0);
    let (nautical_dawn, nautical_dusk) = rise_set(-12.0);
    let (night_end, night) = rise_set(-18.0);
    let (golden_hour_end, golden_hour) = rise_set(6.0);

    SunTimes {
        solar_noon: ts(from_julian(j_noon)),
        nadir: ts(from_julian(j_noon - 0.5)),
        sunrise,
        sunset,
        sunrise_end,
        sunset_start,
        dawn,
        dusk,
        nautical_dawn,
        nautical_dusk,
        night_end,
        night,
        golden_hour_end,
        golden_hour,
    }
}
