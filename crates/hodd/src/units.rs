//! Config value parsers: durations (`6h`, `15m`, `1h30m`), sizes (`50GiB`), daily windows
//! (`04:00-07:00`).

use std::time::Duration;

use anyhow::{Context, Result, bail};
use hodd_repo::jiff::ZonedDateTime;

/// `1h30m`, `90s`, `15m`, `2d`. At least one `<number><unit>` group.
/// Groups add in any order, including repeated units. Callers set field-specific
/// limits (for example, `status --max-age` can request zero age).
pub fn parse_duration(s: &str) -> Result<Duration> {
    let s = s.trim();
    if s.is_empty() {
        bail!("empty duration");
    }
    let mut total = 0u64;
    let mut num = String::new();
    for c in s.chars() {
        if c.is_ascii_digit() {
            num.push(c);
            continue;
        }
        let n: u64 = num
            .parse()
            .with_context(|| format!("duration `{s}`: number expected before `{c}`"))?;
        num.clear();
        let mult = match c {
            's' => 1,
            'm' => 60,
            'h' => 3600,
            'd' => 86_400,
            _ => bail!("duration `{s}`: unknown unit `{c}` (use s, m, h, d)"),
        };
        total = n
            .checked_mul(mult)
            .and_then(|v| total.checked_add(v))
            .with_context(|| format!("duration `{s}` overflows"))?;
    }
    if !num.is_empty() {
        bail!("duration `{s}`: unit missing after `{num}`");
    }
    Ok(Duration::from_secs(total))
}

/// `50GiB`, `10MB`, `512KiB`, `123` (bytes). Decimal (`kB`, `MB`, ...) and binary
/// (`KiB`, `MiB`, ...) units, case-insensitive.
pub fn parse_size(s: &str) -> Result<u64> {
    let t = s.trim();
    let split = t.find(|c: char| !c.is_ascii_digit()).unwrap_or(t.len());
    let (n, unit) = t.split_at(split);
    let n: u64 = n
        .parse()
        .with_context(|| format!("size `{s}`: number expected"))?;
    let mult: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1,
        "k" | "kb" => 1000,
        "m" | "mb" => 1000_u64.pow(2),
        "g" | "gb" => 1000_u64.pow(3),
        "t" | "tb" => 1000_u64.pow(4),
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        "tib" => 1 << 40,
        u => bail!("size `{s}`: unknown unit `{u}`"),
    };
    n.checked_mul(mult)
        .with_context(|| format!("size `{s}` overflows"))
}

/// A daily local-time window `HH:MM-HH:MM`, start inclusive, end exclusive; may wrap
/// midnight (`23:00-01:00`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TimeWindow {
    start: u32,
    end: u32,
}

fn minutes(s: &str) -> Result<u32> {
    let (h, m) = s
        .trim()
        .split_once(':')
        .with_context(|| format!("`{s}`: HH:MM expected"))?;
    let h: u32 = h.parse().with_context(|| format!("`{s}`: bad hour"))?;
    let m: u32 = m.parse().with_context(|| format!("`{s}`: bad minute"))?;
    if h > 23 || m > 59 {
        bail!("`{s}`: out of range");
    }
    Ok(h * 60 + m)
}

/// The canonical `HH:MM-HH:MM` spelling, which [`TimeWindow::parse`] reads back.
impl std::fmt::Display for TimeWindow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{:02}:{:02}-{:02}:{:02}",
            self.start / 60,
            self.start % 60,
            self.end / 60,
            self.end % 60
        )
    }
}

impl TimeWindow {
    pub fn parse(s: &str) -> Result<Self> {
        let (a, b) = s
            .split_once('-')
            .with_context(|| format!("time window `{s}`: HH:MM-HH:MM expected"))?;
        let w = Self {
            start: minutes(a)?,
            end: minutes(b)?,
        };
        if w.start == w.end {
            bail!("time window `{s}` is empty");
        }
        Ok(w)
    }

    /// Is `hour:minute` inside the window?
    fn contains(&self, hour: u32, minute: u32) -> bool {
        let t = hour * 60 + minute;
        if self.start < self.end {
            (self.start..self.end).contains(&t)
        } else {
            t >= self.start || t < self.end
        }
    }

    /// Does the window contain any instant from now through the end of the allowance?
    pub fn intersects(&self, now: &ZonedDateTime, allowance: Duration) -> bool {
        let end = now.timestamp().as_nanosecond() + allowance.as_nanos().cast_signed();
        let zone = now.time_zone();
        let mut local = now.clone();
        let mut transitions = zone.following(now.timestamp());
        loop {
            let hour = u32::from(local.hour().unsigned_abs());
            let minute = u32::from(local.minute().unsigned_abs());
            if self.contains(hour, minute) {
                return true;
            }

            // Within a constant-offset segment, civil time advances at the same rate
            // as elapsed time. Recompute at each transition for skipped or repeated times.
            let minutes_until_start = (self.start + 1440 - (hour * 60 + minute)) % 1440;
            let seconds_until_start =
                minutes_until_start * 60 - u32::from(local.second().unsigned_abs());
            let next_start = local.timestamp().as_nanosecond()
                + i128::from(seconds_until_start) * 1_000_000_000
                - i128::from(local.subsec_nanosecond());
            let transition = transitions.next().map(|change| change.timestamp());
            if next_start <= end && transition.is_none_or(|at| next_start < at.as_nanosecond()) {
                return true;
            }
            match transition {
                Some(at) if at.as_nanosecond() <= end => {
                    local = at.to_zoned_datetime(zone.clone());
                }
                _ => return false,
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() -> Result<()> {
        assert_eq!(parse_duration("6h")?, Duration::from_secs(6 * 3600));
        assert_eq!(parse_duration("1h30m")?, Duration::from_secs(5400));
        assert_eq!(parse_duration("90s")?, Duration::from_secs(90));
        assert_eq!(parse_duration("2d")?, Duration::from_secs(172_800));
        for bad in ["", "6", "h", "6x", "1h3"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
        Ok(())
    }

    #[test]
    fn sizes() -> Result<()> {
        assert_eq!(parse_size("50GiB")?, 50 << 30);
        assert_eq!(parse_size("10MB")?, 10_000_000);
        assert_eq!(parse_size("123")?, 123);
        assert_eq!(parse_size("1 kib")?, 1024);
        assert!(parse_size("1XB").is_err());
        assert!(parse_size("GiB").is_err());
        Ok(())
    }

    #[test]
    fn windows() -> Result<()> {
        let w = TimeWindow::parse("04:00-07:00")?;
        assert!(w.contains(4, 0));
        assert!(w.contains(6, 59));
        assert!(!w.contains(7, 0));
        assert!(!w.contains(3, 59));
        let wrap = TimeWindow::parse("23:00-01:00")?;
        assert!(wrap.contains(23, 30));
        assert!(wrap.contains(0, 30));
        assert!(!wrap.contains(1, 0));
        assert!(TimeWindow::parse("04:00-04:00").is_err());
        assert!(TimeWindow::parse("25:00-04:00").is_err());
        Ok(())
    }

    #[test]
    fn window_intersections() -> Result<()> {
        for (window, now, seconds, expected) in [
            ("04:00-07:00", "2026-01-01T22:00:00[UTC]", 23_400, true),
            ("04:00-07:00", "2026-01-01T21:30:00[UTC]", 23_400, true),
            ("04:00-07:00", "2026-01-01T21:29:59[UTC]", 23_400, false),
            ("04:00-07:00", "2026-01-01T03:59:00[UTC]", 23_400, true),
            ("04:00-07:00", "2026-01-01T07:00:00[UTC]", 23_400, false),
            ("23:00-01:00", "2026-01-01T00:59:59[UTC]", 0, true),
            ("23:00-01:00", "2026-01-01T22:59:59.5[UTC]", 1, true),
            (
                "02:00-02:30",
                "2026-03-08T01:59:59-05:00[America/New_York]",
                1,
                false,
            ),
            (
                "02:00-03:30",
                "2026-03-08T01:59:59-05:00[America/New_York]",
                1,
                true,
            ),
            (
                "01:15-01:45",
                "2026-11-01T01:59:59-04:00[America/New_York]",
                901,
                true,
            ),
        ] {
            let w = TimeWindow::parse(window)?;
            assert_eq!(
                w.intersects(&now.parse()?, Duration::from_secs(seconds)),
                expected,
                "{window} at {now} for {seconds}s"
            );
        }
        Ok(())
    }
}
