//! Jalali (Solar Hijri) calendar conversion, a port of the standard `jalaali-js` algorithm.
//!
//! Valid for Jalali years -61..=3177. Only calendar dates are converted here; turning a date into
//! a Tehran local midnight is left to Postgres (see [`crate::report_range`]).

use chrono::{Datelike, Duration, NaiveDate};

const BREAKS: [i64; 20] = [
    -61, 9, 38, 199, 426, 686, 756, 818, 1111, 1181, 1210, 1635, 2060, 2097, 2192, 2262, 2324,
    2394, 2456, 3178,
];

/// A Jalali calendar date.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct JalaliDate {
    /// Jalali year, such as 1405.
    pub year: i32,
    /// Month, 1 (Farvardin) to 12 (Esfand).
    pub month: u32,
    /// Day of the month, starting at 1.
    pub day: u32,
}

struct Cal {
    /// 0 for a leap year, else 1..=3 (years since the last leap year).
    leap: i64,
    /// Gregorian year in which Jalali `year` starts.
    gy: i64,
    /// March day of Farvardin 1 in that Gregorian year.
    march: i64,
}

fn cal(jy: i64) -> Option<Cal> {
    if jy < BREAKS[0] || jy >= BREAKS[BREAKS.len() - 1] {
        return None;
    }
    let gy = jy + 621;
    let mut leap_j = -14;
    let mut jp = BREAKS[0];
    let mut jump = 0;
    for &jm in &BREAKS[1..] {
        jump = jm - jp;
        if jy < jm {
            break;
        }
        leap_j += jump.div_euclid(33) * 8 + jump.rem_euclid(33).div_euclid(4);
        jp = jm;
    }
    let mut n = jy - jp;
    leap_j += n.div_euclid(33) * 8 + (n.rem_euclid(33) + 3).div_euclid(4);
    if jump.rem_euclid(33) == 4 && jump - n == 4 {
        leap_j += 1;
    }
    let leap_g = gy.div_euclid(4) - ((gy.div_euclid(100) + 1) * 3).div_euclid(4) - 150;
    let march = 20 + leap_j - leap_g;
    if jump - n < 6 {
        n = n - jump + (jump + 4).div_euclid(33) * 33;
    }
    let mut leap = (n + 1).rem_euclid(33) - 1;
    leap = leap.rem_euclid(4);
    Some(Cal { leap, gy, march })
}

/// Whether the Jalali year is a leap year (Esfand has 30 days); `None` outside -61..=3177.
pub fn is_leap(year: i32) -> Option<bool> {
    cal(year as i64).map(|c| c.leap == 0)
}

/// Days in a Jalali month: 31 for months 1..=6, 30 for 7..=11, Esfand 29 or 30. `None` for a month
/// outside 1..=12 and for Esfand of a year outside -61..=3177; the other months do not depend on the
/// year, which is then not checked.
pub fn month_len(year: i32, month: u32) -> Option<u32> {
    match month {
        1..=6 => Some(31),
        7..=11 => Some(30),
        12 => is_leap(year).map(|l| if l { 30 } else { 29 }),
        _ => None,
    }
}

/// Jalali to Gregorian; `None` when the date does not exist or is out of range.
pub fn to_gregorian(d: JalaliDate) -> Option<NaiveDate> {
    if d.day == 0 || d.day > month_len(d.year, d.month)? {
        return None;
    }
    let c = cal(d.year as i64)?;
    let m = d.month as i64;
    let first = NaiveDate::from_ymd_opt(c.gy as i32, 3, 1)? + Duration::days(c.march - 1);
    let offset = (m - 1) * 31 - m.div_euclid(7) * (m - 7) + d.day as i64 - 1;
    Some(first + Duration::days(offset))
}

/// Gregorian to Jalali; `None` when out of range.
pub fn from_gregorian(g: NaiveDate) -> Option<JalaliDate> {
    let mut jy = g.year() as i64 - 621;
    let c = match cal(jy) {
        Some(c) => c,
        // The last supported year ends in the Gregorian year after the one it starts in.
        None => {
            jy -= 1;
            cal(jy)?
        }
    };
    let first = NaiveDate::from_ymd_opt(c.gy as i32, 3, 1)? + Duration::days(c.march - 1);
    let mut k = (g - first).num_days();
    if k >= 0 {
        if k <= 185 {
            return Some(JalaliDate {
                year: jy as i32,
                month: (1 + k.div_euclid(31)) as u32,
                day: (k.rem_euclid(31) + 1) as u32,
            });
        }
        k -= 186;
    } else {
        jy -= 1;
        k += 179;
        if c.leap == 1 {
            k += 1;
        }
    }
    let d = JalaliDate {
        year: jy as i32,
        month: (7 + k.div_euclid(30)) as u32,
        day: (k.rem_euclid(30) + 1) as u32,
    };
    // Days before the first supported year and after the last one end up outside its months.
    let exists = cal(jy).is_some() && d.day <= month_len(d.year, d.month)?;
    exists.then_some(d)
}

/// First day (as a Gregorian date) of the Jalali month after `(year, month)`. `None` for a month
/// outside 1..=12 and when that next month is in a year outside -61..=3177.
pub fn next_month_start(year: i32, month: u32) -> Option<NaiveDate> {
    let (y, m) = match month {
        1..=11 => (year, month + 1),
        12 => (year.checked_add(1)?, 1),
        _ => return None,
    };
    to_gregorian(JalaliDate {
        year: y,
        month: m,
        day: 1,
    })
}

#[cfg(test)]
mod tests {
    #![allow(
        clippy::unwrap_used,
        clippy::expect_used,
        reason = "a failed test should panic"
    )]
    use super::*;

    fn g(y: i32, m: u32, d: u32) -> NaiveDate {
        NaiveDate::from_ymd_opt(y, m, d).unwrap()
    }

    fn j(year: i32, month: u32, day: u32) -> JalaliDate {
        JalaliDate { year, month, day }
    }

    #[test]
    fn known_dates_round_trip() {
        for (jd, gd) in [
            (j(1403, 1, 1), g(2024, 3, 20)),
            (j(1404, 1, 1), g(2025, 3, 21)),
            (j(1399, 12, 30), g(2021, 3, 20)),
            (j(1400, 1, 1), g(2021, 3, 21)),
            (j(1402, 12, 29), g(2024, 3, 19)),
            (j(1404, 12, 29), g(2026, 3, 20)),
            (j(1405, 1, 1), g(2026, 3, 21)),
            (j(1405, 9, 23), g(2026, 12, 14)),
        ] {
            assert_eq!(to_gregorian(jd), Some(gd), "{jd:?}");
            assert_eq!(from_gregorian(gd), Some(jd), "{gd}");
        }
    }

    #[test]
    fn leap_years_and_esfand_length() {
        assert_eq!(is_leap(1399), Some(true));
        assert_eq!(is_leap(1403), Some(true));
        assert_eq!(is_leap(1402), Some(false));
        assert_eq!(month_len(1399, 12), Some(30));
        assert_eq!(month_len(1402, 12), Some(29));
        // Esfand 30 does not exist in a common year.
        assert_eq!(to_gregorian(j(1402, 12, 30)), None);
        assert_eq!(to_gregorian(j(1402, 13, 1)), None);
        assert_eq!(to_gregorian(j(1402, 1, 0)), None);
    }

    #[test]
    fn every_day_round_trips_across_a_wide_span() {
        let mut d = g(1990, 1, 1);
        let mut prev: Option<JalaliDate> = None;
        while d < g(2060, 1, 1) {
            let jd = from_gregorian(d).unwrap();
            assert_eq!(to_gregorian(jd), Some(d), "{d}");
            if let Some(p) = prev {
                assert!(jd > p);
            }
            prev = Some(jd);
            d += Duration::days(1);
        }
    }

    #[test]
    fn month_starts() {
        assert_eq!(next_month_start(1403, 12), Some(g(2025, 3, 21)));
        assert_eq!(next_month_start(1402, 12), Some(g(2024, 3, 20)));
        assert_eq!(next_month_start(1405, 6), Some(g(2026, 9, 23)));
        assert_eq!(next_month_start(1405, 7), Some(g(2026, 10, 23)));
    }

    #[test]
    fn what_is_out_of_range_is_none() {
        for (year, month) in [
            (i32::MAX, 12),
            (i32::MAX, 1),
            (i32::MIN, 1),
            (3177, 12),
            (1405, 0),
            (1405, 13),
            (1405, u32::MAX),
        ] {
            assert_eq!(next_month_start(year, month), None, "{year}/{month}");
        }
        assert!(next_month_start(3177, 11).is_some());
        assert!(next_month_start(-61, 1).is_some());
        assert_eq!((is_leap(-62), is_leap(3178)), (None, None));
        assert_eq!((month_len(3178, 12), month_len(1405, 13)), (None, None));
        assert_eq!(month_len(3178, 1), Some(31));
    }

    #[test]
    fn the_first_and_the_last_day_convert_both_ways_and_their_neighbours_do_not() {
        for (year, month, day, outside) in [(-61, 1, 1, -1), (3177, 12, 29, 1)] {
            let day = if month == 12 && is_leap(year) == Some(true) {
                30
            } else {
                day
            };
            let d = JalaliDate { year, month, day };
            let g = to_gregorian(d).unwrap();
            assert_eq!(from_gregorian(g), Some(d));
            assert_eq!(from_gregorian(g + Duration::days(outside)), None, "{d:?}");
            // A whole year inwards, over the turn of the Gregorian year.
            for n in 0..=366 {
                let g = g - Duration::days(outside * n);
                assert_eq!(from_gregorian(g).and_then(to_gregorian), Some(g), "{g}");
            }
        }
    }
}
