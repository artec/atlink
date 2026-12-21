use super::*;
use jiff::{Timestamp, ToSpan, tz::TimeZone};
pub(super) fn now() -> i64 {
    Timestamp::now().as_millisecond()
}
pub(super) fn next(rule: &ScheduleTimeRule, after: i64) -> Option<i64> {
    if !rule.valid() {
        return None;
    }
    use ScheduleTimeRule::*;
    let (day, h, m, name) = match rule {
        OnceAt { at_ms } => return (*at_ms > after).then_some(*at_ms),
        FixedInterval {
            anchor_ms,
            every_ms,
        } => {
            if *anchor_ms > after {
                return Some(*anchor_ms);
            }
            let every = *every_ms as i64;
            return after.checked_add(every - (after - anchor_ms) % every);
        }
        Daily {
            hour,
            minute,
            timezone,
        } => (None, *hour, *minute, timezone),
        Weekly {
            weekday,
            hour,
            minute,
            timezone,
        } => (Some(*weekday), *hour, *minute, timezone),
    };
    let zone = TimeZone::get(name).ok()?;
    let start = Timestamp::from_millisecond(after)
        .ok()?
        .to_zoned(zone.clone())
        .date();
    for offset in 0i64..=15 {
        let date = start.checked_add(offset.days()).ok()?;
        if day.is_some_and(|v| date.weekday().to_monday_one_offset() != v as i8) {
            continue;
        }
        let civil = date.at(h as i8, m as i8, 0, 0);
        let ts = zone.to_ambiguous_timestamp(civil).earlier().ok()?;
        if ts.as_millisecond() > after && ts.to_zoned(zone.clone()).datetime() == civil {
            return Some(ts.as_millisecond());
        }
    }
    None
}
pub(super) fn previous(d: &CreateScheduleDraft, at: i64) -> Option<String> {
    if !d.previous_day {
        return None;
    }
    let name = match &d.time {
        ScheduleTimeRule::Daily { timezone, .. } | ScheduleTimeRule::Weekly { timezone, .. } => {
            timezone
        }
        _ => return None,
    };
    let date = Timestamp::from_millisecond(at)
        .ok()?
        .in_tz(name)
        .ok()?
        .date()
        .yesterday()
        .ok()?;
    Some(format!("{date} ({name})"))
}
#[test]
fn calendar() {
    use ScheduleTimeRule::*;
    assert_eq!(next(&OnceAt { at_ms: 7 }, 7), None);
    assert_eq!(
        next(
            &FixedInterval {
                anchor_ms: 50,
                every_ms: 1000
            },
            3051
        ),
        Some(4050)
    );
    assert_eq!(
        next(
            &Daily {
                hour: 9,
                minute: 0,
                timezone: "Asia/Shanghai".into()
            },
            0
        ),
        Some(3600000)
    );
    assert_eq!(
        next(
            &Weekly {
                weekday: 5,
                hour: 0,
                minute: 0,
                timezone: "UTC".into()
            },
            0
        ),
        Some(86400000)
    );
    let t = |s: &str| s.parse::<Timestamp>().unwrap().as_millisecond();
    assert_eq!(
        next(
            &Daily {
                hour: 2,
                minute: 30,
                timezone: "America/New_York".into()
            },
            t("2026-03-08T05:00:00Z")
        ),
        Some(t("2026-03-09T06:30:00Z"))
    );
}
