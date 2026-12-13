//! UTC service timestamps. Serde uses Z while signed text uses +00:00.
//! The subsecond field also preserves leap seconds beyond the preceding second.
use jiff::Timestamp;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

// Bounds of the previous UTC representation, including extended Serde years.
const MIN_SEC: i64 = -8334601228800;
const MAX_EXCLUSIVE: i64 = 8210266876800;
const CYCLE: i64 = 146097 * 86400;
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stamp {
    sec: i64,
    sub: u32,
}
fn digits(s: &str) -> Option<i64> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse().ok()
}
impl Stamp {
    fn parse(raw: &str, serde_mode: bool) -> Option<Self> {
        let s = if serde_mode { raw.trim() } else { raw };
        if !s.is_ascii() {
            return None;
        }
        let signed = s.starts_with(['+', '-']);
        if signed && !serde_mode {
            return None;
        }
        let start = usize::from(signed);
        let end = s[start..].find('-')? + start;
        if !signed && end != 4 {
            return None;
        }
        let mut year = digits(&s[start..end])?;
        if s.starts_with('-') {
            year = year.checked_neg()?
        }
        if !(-262143..=262142).contains(&year) {
            return None;
        }
        let rem = &s[end..];
        if rem.len() < 16
            || !matches!(rem.as_bytes()[6], b'T' | b't' | b' ')
            || &rem[3..4] != "-"
            || &rem[9..10] != ":"
            || &rem[12..13] != ":"
        {
            return None;
        }
        for pos in [1, 4, 7, 10, 13] {
            digits(&rem[pos..pos + 2])?;
        }
        let second = digits(&rem[13..15])?;
        if second > 60 || digits(&rem[7..9])? > 23 || digits(&rem[10..12])? > 59 {
            return None;
        }
        let mut rest = &rem[15..];
        let mut sub = 0;
        if let Some(f) = rest.strip_prefix('.') {
            let len = f.bytes().take_while(u8::is_ascii_digit).count();
            let n = len.min(9);
            sub = (digits(&f[..n])? as u32) * 10u32.pow((9 - n) as u32);
            rest = &f[len..];
        }
        let offset = if rest.eq_ignore_ascii_case("Z") {
            0
        } else {
            if !rest.starts_with(['+', '-']) {
                return None;
            }
            let m = match rest.len() {
                6 if &rest[3..4] == ":" => 4,
                5 if serde_mode => 3,
                _ => return None,
            };
            let (hh, mm) = (digits(&rest[1..3])?, digits(&rest[m..])?);
            if hh > 23 || mm > 59 {
                return None;
            }
            (if rest.starts_with('-') { -1 } else { 1 }) * (hh * 3600 + mm * 60)
        };
        // Project into a Gregorian cycle inside Jiff's range before calendar validation.
        let cycles = (year - 2000).div_euclid(400);
        let local = format!(
            "{:04}{}T{}{:02}Z",
            year - cycles * 400,
            &rem[..6],
            &rem[7..13],
            second.min(59)
        );
        let sec = local.parse::<Timestamp>().ok()?.as_second() + cycles * CYCLE - offset;
        if second == 60 {
            sub += 1_000_000_000
        }
        (MIN_SEC..MAX_EXCLUSIVE)
            .contains(&sec)
            .then_some(Self { sec, sub })
    }
    fn fmt(self, z: bool) -> String {
        let local = self.sec;
        let cycles = (local - 946684800).div_euclid(CYCLE);
        let v = Timestamp::from_second(local - cycles * CYCLE)
            .unwrap()
            .to_string();
        let year = v[..4].parse::<i64>().unwrap() + cycles * 400;
        let yr = if (0..=9999).contains(&year) {
            format!("{year:04}")
        } else {
            format!("{year:+05}")
        };
        let ss = if self.sub >= 1_000_000_000 {
            "60"
        } else {
            &v[17..19]
        };
        let mut out = format!("{}{}{}", yr, &v[4..17], ss);
        let f = self.sub % 1_000_000_000;
        if f != 0 {
            let n = if f.is_multiple_of(1_000_000) {
                3
            } else if f.is_multiple_of(1000) {
                6
            } else {
                9
            };
            out.push('.');
            out.push_str(&format!("{f:09}")[..n]);
        }
        out.push_str(if z { "Z" } else { "+00:00" });
        out
    }

    /// Parse an explicit RFC 3339 field, independently of Serde's legacy extensions.
    pub fn parse_from_rfc3339(s: &str) -> Result<Self, InvalidTimestamp> {
        Self::parse(s, false).ok_or(InvalidTimestamp)
    }
    /// Explicit UTC representation used in hashes and signature preimages.
    pub fn to_rfc3339(&self) -> String {
        self.fmt(false)
    }

    pub fn now() -> Self {
        let n = Timestamp::now().as_nanosecond();
        Self {
            sec: n.div_euclid(1_000_000_000) as i64,
            sub: n.rem_euclid(1_000_000_000) as u32,
        }
    }
    pub fn timestamp_subsec_nanos(self) -> u32 {
        self.sub
    }

    /// Shift a UTC instant without allowing saturation or integer wraparound.
    pub fn checked_add_seconds(self, delta: i64) -> Option<Self> {
        if delta == 0 {
            return Some(self);
        }
        let leap = self.sub >= 1_000_000_000;
        let adjusted = if leap && delta < 0 { delta + 1 } else { delta };
        let sec = self.sec.checked_add(adjusted)?;
        if !(MIN_SEC..MAX_EXCLUSIVE).contains(&sec) {
            return None;
        }
        Some(Self {
            sec,
            sub: self.sub % 1_000_000_000,
        })
    }
    /// Signed skew, truncated toward zero. Only leap seconds at the endpoints are known.
    pub fn whole_seconds_since(self, other: Self) -> i64 {
        let mut s = self.sec - other.sec;
        if self.sec > other.sec && other.sub >= 1_000_000_000 {
            s += 1;
        }
        if self.sec < other.sec && self.sub >= 1_000_000_000 {
            s -= 1;
        }
        let ns = s as i128 * 1_000_000_000 + self.sub as i128 - other.sub as i128;
        (ns / 1_000_000_000) as i64
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InvalidTimestamp;
impl std::fmt::Display for InvalidTimestamp {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("invalid timestamp")
    }
}
impl std::error::Error for InvalidTimestamp {}

impl Serialize for Stamp {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.fmt(true))
    }
}
impl<'de> Deserialize<'de> for Stamp {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        Self::parse(&String::deserialize(d)?, true)
            .ok_or_else(|| serde::de::Error::custom("invalid timestamp"))
    }
}
