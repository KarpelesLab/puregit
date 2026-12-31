//! The local time zone: how far from UTC a clock on the wall is at a moment.
//!
//! git records the local offset with every commit, tag and reflog entry
//! (`1700000000 +0900`). The standard library knows only UTC, so this module
//! finds the zone the way the C library does and evaluates it:
//!
//! - the `TZ` environment variable, if set: the name of a file in the system's
//!   zone database (`Europe/Paris`), the path of one, or a POSIX rule
//!   (`EST5EDT,M3.2.0,M11.1.0`). A leading `:` is skipped, an empty value is
//!   UTC, and so is one that means nothing;
//! - else the file `/etc/localtime`.
//!
//! Zone files are in the TZif format of RFC 8536: a table of the past and
//! near-future changes of the offset, then a POSIX rule for what follows.
//!
//! Windows keeps its zones elsewhere, out of reach without calling the system
//! directly. `TZ` works there if it is a POSIX rule; otherwise the zone is UTC.

use alloc::vec::Vec;
use std::path::{Path, PathBuf};

const DAY: i64 = 86_400;

/// No zone file comes near this size; it bounds what a stray `TZ` can make us
/// read.
const MAX_FILE: u64 = 1 << 20;

/// Days since 1970-01-01 of a date in the (proleptic) Gregorian calendar. The
/// day may lie outside the month, counting on into the ones around it.
pub(crate) fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    // Years are counted from March, which puts the leap day at the end.
    let year = if month <= 2 { year - 1 } else { year };
    let era = year.div_euclid(400);
    let year_of_era = year.rem_euclid(400);
    let day_of_year = (153 * ((month + 9) % 12) + 2) / 5 + day - 1;
    era * 146_097 + year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year - 719_468
}

/// The Gregorian year that day number `days` (since 1970-01-01) is in.
fn year_of(days: i64) -> i64 {
    // 400 years are exactly 146097 days, so this is off by one at most.
    let mut year = 1970 + (days * 400).div_euclid(146_097);
    while days_from_civil(year, 1, 1) > days {
        year -= 1;
    }
    while days_from_civil(year + 1, 1, 1) <= days {
        year += 1;
    }
    year
}

/// What a zone's clocks show at some moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Offset {
    /// Seconds to add to UTC.
    pub(crate) seconds: i64,
    /// Whether this is daylight saving time, by the zone's own definition: in
    /// Ireland the winter is.
    pub(crate) daylight: bool,
}

const UTC: Offset = Offset {
    seconds: 0,
    daylight: false,
};

impl Offset {
    /// As git writes it, `+hhmm`. Seconds, which only historical offsets have,
    /// are dropped.
    pub(crate) fn text(self) -> Vec<u8> {
        minutes_text(self.seconds / 60)
    }
}

/// An offset in minutes east of UTC, as git writes it: `+hhmm`.
pub(crate) fn minutes_text(minutes: i64) -> Vec<u8> {
    let sign = if minutes < 0 { '-' } else { '+' };
    let m = minutes.abs();
    alloc::format!("{sign}{:02}{:02}", m / 60, m % 60).into_bytes()
}

/// A time zone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Zone {
    /// The same offset at all times.
    Fixed(Offset),
    /// A POSIX rule.
    Rule(Rule),
    /// What a TZif file holds.
    Table(Table),
}

/// The content of a TZif file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Table {
    /// In effect before the first change.
    first: Offset,
    /// When the offset changes, ascending, and what to.
    changes: Vec<(i64, Offset)>,
    /// What applies from the last change on, if not its offset forever.
    after: Option<Rule>,
}

impl Zone {
    /// Coordinated universal time.
    pub(crate) fn utc() -> Zone {
        Zone::Fixed(UTC)
    }

    /// The zone of this process, as described in the [module](self).
    pub(crate) fn local() -> Zone {
        let var = |name: &str| std::env::var_os(name).map(|v| v.to_string_lossy().into_owned());
        Zone::from_settings(var("TZ").as_deref(), var("TZDIR").as_deref())
    }

    /// [`Zone::local`] for these values of `TZ` and `TZDIR` (where the zone
    /// database is).
    fn from_settings(tz: Option<&str>, dir: Option<&str>) -> Zone {
        let Some(tz) = tz else {
            if cfg!(windows) {
                return Zone::utc();
            }
            return Zone::read(Path::new("/etc/localtime")).unwrap_or(Zone::utc());
        };
        let name = tz.strip_prefix(':').unwrap_or(tz);
        if name.is_empty() {
            return Zone::utc();
        }
        let dir = dir.filter(|d| !d.is_empty());
        // An absolute path replaces the directory.
        let file: PathBuf = Path::new(dir.unwrap_or("/usr/share/zoneinfo")).join(name);
        Zone::read(&file)
            .or_else(|| Zone::parse_rule(name))
            .unwrap_or(Zone::utc())
    }

    /// Reads a TZif file. `None` if there is none of use at `path`.
    fn read(path: &Path) -> Option<Zone> {
        use std::io::Read;
        // Not a device, say, that would never end or have side effects.
        if !std::fs::metadata(path).ok()?.is_file() {
            return None;
        }
        let mut data = Vec::new();
        let file = std::fs::File::open(path).ok()?;
        file.take(MAX_FILE).read_to_end(&mut data).ok()?;
        Zone::parse_file(&data)
    }

    /// Parses the content of a TZif file, `None` if it is malformed.
    pub(crate) fn parse_file(data: &[u8]) -> Option<Zone> {
        // Old readers take the first block, with 32-bit times. From version 2
        // on, a second one repeats it with 64 bits, followed by the rule.
        let (header, rest) = Header::parse(data)?;
        if header.version == 0 {
            return Some(Zone::Table(header.table(rest, 4)?.0));
        }
        let (header, rest) = Header::parse(rest.get(header.size(4)..)?)?;
        let (mut table, footer) = header.table(rest, 8)?;
        let rule = footer.strip_prefix(b"\n")?;
        let rule = &rule[..rule.iter().position(|&b| b == b'\n')?];
        table.after = std::str::from_utf8(rule).ok().and_then(Rule::parse);
        Some(Zone::Table(table))
    }

    /// Parses a POSIX rule, `None` if it is not one.
    pub(crate) fn parse_rule(rule: &str) -> Option<Zone> {
        Rule::parse(rule).map(Zone::Rule)
    }

    /// The offset at `time`, in seconds since 1970 UTC.
    pub(crate) fn at(&self, time: i64) -> Offset {
        match self {
            Zone::Fixed(offset) => *offset,
            Zone::Rule(rule) => rule.at(time),
            Zone::Table(table) => {
                let past = table.changes.partition_point(|(from, _)| *from <= time);
                match (&table.after, past.checked_sub(1)) {
                    (Some(rule), _) if past == table.changes.len() => rule.at(time),
                    (_, Some(last)) => table.changes[last].1,
                    (_, None) => table.first,
                }
            }
        }
    }

    /// The moment the clocks show `local`, which is what they show expressed as
    /// if it was seconds since 1970 UTC.
    ///
    /// Changes of the offset make some times come twice and others never. The
    /// choice then is that of the C library, and with it git's: starting at
    /// `local` read as UTC, the guess is corrected by its error until it is
    /// right. If there is no such time, that ends up going back and forth
    /// between two guesses, of which the one in daylight saving time is taken.
    pub(crate) fn moment(&self, local: i64) -> i64 {
        let next = |t: i64| local - self.at(t).seconds;
        let (mut before, mut guess) = (local, next(local));
        // One or two rounds do; the limit is for zones that make no sense.
        for _ in 0..8 {
            let after = next(guess);
            if after == guess {
                break;
            }
            if after == before {
                // `guess` and `after` alternate: neither is right.
                let daylight = |t| self.at(t).daylight;
                return if daylight(guess) && !daylight(after) {
                    guess
                } else {
                    after
                };
            }
            (before, guess) = (guess, after);
        }
        guess
    }
}

/// The header of a TZif data block: how many of each thing it holds.
struct Header {
    version: u8,
    utc_flags: usize,
    standard_flags: usize,
    leap_seconds: usize,
    changes: usize,
    types: usize,
    name_bytes: usize,
}

impl Header {
    const SIZE: usize = 44;

    /// Splits `data` into its header and what follows.
    fn parse(data: &[u8]) -> Option<(Header, &[u8])> {
        let (head, rest) = data.split_at_checked(Header::SIZE)?;
        if !head.starts_with(b"TZif") {
            return None;
        }
        let count = |i: usize| -> Option<usize> {
            let n = u32::from_be_bytes(head[20 + 4 * i..][..4].try_into().ok()?);
            // More than the file could hold; also keeps the sums from
            // overflowing.
            usize::try_from(n).ok().filter(|n| *n <= MAX_FILE as usize)
        };
        let header = Header {
            version: head[4],
            utc_flags: count(0)?,
            standard_flags: count(1)?,
            leap_seconds: count(2)?,
            changes: count(3)?,
            types: count(4)?,
            name_bytes: count(5)?,
        };
        Some((header, rest))
    }

    /// The size of the block that follows, with times of `width` bytes.
    fn size(&self, width: usize) -> usize {
        self.changes * (width + 1)
            + self.types * 6
            + self.name_bytes
            + self.leap_seconds * (width + 4)
            + self.standard_flags
            + self.utc_flags
    }

    /// Reads that block, and returns what follows it.
    fn table<'a>(&self, data: &'a [u8], width: usize) -> Option<(Table, &'a [u8])> {
        let (block, rest) = data.split_at_checked(self.size(width))?;
        let (times, block) = block.split_at(self.changes * width);
        let (indexes, block) = block.split_at(self.changes);
        let types: Vec<Offset> = block[..self.types * 6]
            .as_chunks::<6>()
            .0
            .iter()
            .map(|[a, b, c, d, daylight, _name]| Offset {
                seconds: i64::from(i32::from_be_bytes([*a, *b, *c, *d])),
                daylight: *daylight != 0,
            })
            .collect();
        let mut changes = Vec::with_capacity(self.changes);
        for (time, index) in times.chunks_exact(width).zip(indexes) {
            let time = match width {
                4 => i64::from(i32::from_be_bytes(time.try_into().ok()?)),
                _ => i64::from_be_bytes(time.try_into().ok()?),
            };
            changes.push((time, *types.get(usize::from(*index))?));
        }
        if !changes.is_sorted_by_key(|(time, _)| *time) {
            return None;
        }
        let table = Table {
            first: *types.first()?,
            changes,
            after: None,
        };
        Some((table, rest))
    }
}

/// A POSIX time zone rule such as `CET-1CEST,M3.5.0,M10.5.0/3`: the offset of
/// standard time, and possibly that of daylight saving time with the days of
/// the year it starts and ends on.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rule {
    standard: i64,
    daylight: Option<Daylight>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Daylight {
    seconds: i64,
    /// By the clocks before the change, i.e. in standard time...
    start: Change,
    /// ...and in daylight saving time.
    end: Change,
}

/// A yearly change of the clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Change {
    day: YearDay,
    /// Seconds after that day's midnight, possibly on another day.
    time: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YearDay {
    /// `Jn`: the day from 1 to 365, never counting February 29.
    Julian(i64),
    /// `n`: the day from 0 to 365, counting it.
    Zero(i64),
    /// `Mm.w.d`: a weekday (Sunday is 0) of a month, in its given week with
    /// that day; 5 stands for the last.
    Month { month: i64, week: i64, weekday: i64 },
}

impl Change {
    /// The change in `year`, in seconds since 1970 by the clocks before it.
    fn in_year(self, year: i64) -> i64 {
        let day = match self.day {
            YearDay::Zero(n) => days_from_civil(year, 1, 1) + n,
            // Counted from March 1, past the leap day.
            YearDay::Julian(n) if n >= 60 => days_from_civil(year, 3, 1) + n - 60,
            YearDay::Julian(n) => days_from_civil(year, 1, n),
            YearDay::Month {
                month,
                week,
                weekday,
            } => {
                let first = days_from_civil(year, month, 1);
                // 1970-01-01 was a Thursday.
                let day = first + (weekday - (first + 4)).rem_euclid(7) + (week - 1) * 7;
                let next = match month {
                    12 => days_from_civil(year + 1, 1, 1),
                    _ => days_from_civil(year, month + 1, 1),
                };
                if day < next { day } else { day - 7 }
            }
        };
        day * DAY + self.time
    }
}

impl Rule {
    /// Parses `std offset [dst [offset] [,start[/time],end[/time]]]`.
    ///
    /// Without the days, or with ones that make no sense, those of the United
    /// States apply, and what follows a complete rule is not looked at: both as
    /// in the GNU C library.
    fn parse(rule: &str) -> Option<Rule> {
        let mut p = Parser(rule.as_bytes());
        p.name()?;
        let standard = -p.time(24)?;
        if p.0.is_empty() {
            return Some(Rule {
                standard,
                daylight: None,
            });
        }
        p.name()?;
        // An hour ahead, unless it says otherwise.
        let seconds = p.time(24).map_or(standard + 3600, |s| -s);
        let (start, end) = p.changes().unwrap_or_else(|| {
            let sunday = |month, week| Change {
                day: YearDay::Month {
                    month,
                    week,
                    weekday: 0,
                },
                time: 7200,
            };
            (sunday(3, 2), sunday(11, 1))
        });
        Some(Rule {
            standard,
            daylight: Some(Daylight {
                seconds,
                start,
                end,
            }),
        })
    }

    fn at(&self, time: i64) -> Offset {
        let standard = Offset {
            seconds: self.standard,
            daylight: false,
        };
        let Some(daylight) = &self.daylight else {
            return standard;
        };
        // Beyond this there are no dates to speak of, only overflows.
        if time.unsigned_abs() > 1 << 50 {
            return standard;
        }
        // The last change up to now decides. It is in this year or, around the
        // turn of the year or on the southern hemisphere, in a neighbouring
        // one. Daylight saving time that ends just when it starts again goes
        // on, so of two changes at once its start counts as the later.
        let year = year_of((time + self.standard).div_euclid(DAY));
        let last = (year - 1..=year + 1)
            .flat_map(|y| {
                [
                    (daylight.start.in_year(y) - self.standard, true),
                    (daylight.end.in_year(y) - daylight.seconds, false),
                ]
            })
            .filter(|(at, _)| *at <= time)
            .max();
        match last {
            Some((_, true)) => Offset {
                seconds: daylight.seconds,
                daylight: true,
            },
            _ => standard,
        }
    }
}

/// Takes a POSIX rule apart, from the front.
struct Parser<'a>(&'a [u8]);

impl Parser<'_> {
    fn eat(&mut self, byte: u8) -> Option<()> {
        self.0 = self.0.strip_prefix(&[byte])?;
        Some(())
    }

    /// Skips an abbreviation: three letters or more, or anything of that kind
    /// between `<` and `>`.
    fn name(&mut self) -> Option<()> {
        let quoted = self.0.strip_prefix(b"<");
        let text = quoted.unwrap_or(self.0);
        let len = text
            .iter()
            .take_while(|b| match quoted {
                Some(_) => b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-'),
                None => b.is_ascii_alphabetic(),
            })
            .count();
        if len < 3 {
            return None;
        }
        let mut rest = Parser(&text[len..]);
        if quoted.is_some() {
            rest.eat(b'>')?;
        }
        self.0 = rest.0;
        Some(())
    }

    fn number(&mut self) -> Option<i64> {
        let len = self.0.iter().take_while(|b| b.is_ascii_digit()).count();
        let (digits, rest) = self.0.split_at(len);
        let n = std::str::from_utf8(digits).ok()?.parse::<u32>().ok()?;
        self.0 = rest;
        Some(n.into())
    }

    /// `[+|-]hh[:mm[:ss]]` in seconds; what is too large is cut down to the
    /// limits.
    fn time(&mut self, max_hours: i64) -> Option<i64> {
        let mut p = Parser(self.0);
        let negative = p.eat(b'-').is_some();
        if !negative {
            let _ = p.eat(b'+');
        }
        let mut seconds = p.number()?.min(max_hours) * 3600;
        for unit in [60, 1] {
            let mut q = Parser(p.0);
            let Some(n) = q.eat(b':').and_then(|()| q.number()) else {
                break;
            };
            seconds += n.min(59) * unit;
            p = q;
        }
        self.0 = p.0;
        Some(if negative { -seconds } else { seconds })
    }

    /// `,start[/time],end[/time]`.
    fn changes(&mut self) -> Option<(Change, Change)> {
        Some((self.change()?, self.change()?))
    }

    fn change(&mut self) -> Option<Change> {
        let within = |n: i64, min, max| (min..=max).contains(&n).then_some(n);
        self.eat(b',')?;
        let day = if self.eat(b'M').is_some() {
            let month = within(self.number()?, 1, 12)?;
            self.eat(b'.')?;
            let week = within(self.number()?, 1, 5)?;
            self.eat(b'.')?;
            let weekday = within(self.number()?, 0, 6)?;
            YearDay::Month {
                month,
                week,
                weekday,
            }
        } else if self.eat(b'J').is_some() {
            YearDay::Julian(within(self.number()?, 1, 365)?)
        } else {
            YearDay::Zero(within(self.number()?, 0, 365)?)
        };
        // Zone files go beyond POSIX here: up to a week either way.
        let time = match self.eat(b'/') {
            Some(()) => self.time(167)?,
            None => 7200,
        };
        Some(Change { day, time })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rule(s: &str) -> Zone {
        Zone::parse_rule(s).unwrap_or_else(|| panic!("{s} does not parse"))
    }

    fn text(zone: &Zone, time: i64) -> alloc::string::String {
        alloc::string::String::from_utf8(zone.at(time).text()).unwrap()
    }

    #[test]
    fn dates() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(days_from_civil(2000, 2, 29), 11_016);
        assert_eq!(days_from_civil(1600, 3, 1), -135_080);
        assert_eq!(days_from_civil(2023, 2, 30), days_from_civil(2023, 3, 2));
        for year in [1583, 1899, 1900, 1969, 1970, 2000, 2023, 2024, 9999] {
            assert_eq!(year_of(days_from_civil(year, 1, 1)), year);
            assert_eq!(year_of(days_from_civil(year, 12, 31)), year);
        }
    }

    /// What git recorded at these four moments (November 2023, July 2023,
    /// December 2099 and April 2099) with `TZ` set to each rule.
    #[test]
    fn rules_as_recorded_by_git() {
        const TIMES: [i64; 4] = [1_700_000_000, 1_690_000_000, 4_100_000_000, 4_080_000_000];
        for (tz, expected) in [
            ("EST5EDT", ["-0500", "-0400", "-0500", "-0400"]),
            ("EST5", ["-0500"; 4]),
            ("<+0330>-3:30", ["+0330"; 4]),
            ("XYZ-5:45:30", ["+0545"; 4]),
            ("XYZ5:45:30", ["-0545"; 4]),
            ("XYZ0:30", ["-0030"; 4]),
            ("XYZ0:00:59", ["+0000"; 4]),
            (
                "NZST-12NZDT,M9.5.0,M4.1.0/3",
                ["+1300", "+1200", "+1300", "+1200"],
            ),
            ("EST5EDT4", ["-0500", "-0400", "-0500", "-0400"]),
            ("AAA3BBB", ["-0300", "-0200", "-0300", "-0200"]),
            (
                "IST-1GMT0,M10.5.0,M3.5.0/1",
                ["+0000", "+0100", "+0000", "+0100"],
            ),
            // Daylight saving time all year round.
            ("XXX3EDT4,0/0,J365/23", ["-0400"; 4]),
            ("EST5EDT,M3.2.0", ["-0500", "-0400", "-0500", "-0400"]),
            ("EST5EDT,60,300", ["-0500", "-0400", "-0500", "-0400"]),
            ("EST5EDT,J60,J300", ["-0500", "-0400", "-0500", "-0400"]),
            ("EST+25", ["-2400"; 4]),
            ("EST-24", ["+2400"; 4]),
            ("EST5:99", ["-0559"; 4]),
            (
                "<-03>3<-02>,M3.5.0/-2,M10.5.0/-1",
                ["-0300", "-0200", "-0300", "-0200"],
            ),
            (
                "EST5EDT,M3.2.0,M11.1.0junk",
                ["-0500", "-0400", "-0500", "-0400"],
            ),
        ] {
            let zone = rule(tz);
            assert_eq!(TIMES.map(|t| text(&zone, t)), expected, "{tz}");
        }
        for bad in [
            "",
            "A3",
            "AB3",
            "<ab",
            "<ab>3",
            "E1T5",
            "EST5 ",
            "EST5,",
            "iso3166.tab",
            "garbage",
            "No/Such",
        ] {
            assert_eq!(Zone::parse_rule(bad), None, "{bad}");
        }
    }

    #[test]
    fn changes_happen_to_the_second() {
        let new_york = rule("EST5EDT,M3.2.0,M11.1.0");
        // 2023-03-12 07:00 UTC and 2023-11-05 06:00 UTC.
        assert_eq!(text(&new_york, 1_678_604_399), "-0500");
        assert_eq!(text(&new_york, 1_678_604_400), "-0400");
        assert_eq!(text(&new_york, 1_699_163_999), "-0400");
        assert_eq!(text(&new_york, 1_699_164_000), "-0500");
        // The last Sunday of a month that starts on one: 2023-10-29.
        let paris = rule("CET-1CEST,M3.5.0,M10.5.0/3");
        assert_eq!(text(&paris, 1_698_541_199), "+0200");
        assert_eq!(text(&paris, 1_698_541_200), "+0100");
        // Absurd times are no reason to panic.
        for t in [i64::MIN, i64::MAX] {
            assert_eq!(text(&paris, t), "+0100");
        }
    }

    /// Times that come twice or never: the choices of git with these zones.
    #[test]
    fn local_times_to_moments() {
        let local = |d: i64, h: i64, m: i64| d * DAY + h * 3600 + m * 60;
        let new_york = rule("EST5EDT,M3.2.0,M11.1.0");
        let march = days_from_civil(2023, 3, 12);
        let november = days_from_civil(2023, 11, 5);
        assert_eq!(new_york.moment(local(march, 3, 0)), 1_678_604_400);
        assert_eq!(new_york.moment(local(march, 2, 30)), 1_678_606_200);
        assert_eq!(new_york.moment(local(november, 0, 30)), 1_699_158_600);
        assert_eq!(new_york.moment(local(november, 1, 30)), 1_699_162_200);
        assert_eq!(new_york.moment(local(november, 2, 0)), 1_699_167_600);

        let spring = local(days_from_civil(2023, 3, 26), 1, 30);
        let autumn = local(days_from_civil(2023, 10, 29), 1, 30);
        let london = rule("GMT0BST,M3.5.0/1,M10.5.0");
        assert_eq!(london.moment(spring), 1_679_794_200);
        assert_eq!(london.moment(autumn), 1_698_543_000);
        let dublin = rule("IST-1GMT0,M10.5.0,M3.5.0/1");
        assert_eq!(dublin.moment(spring), 1_679_790_600);

        let sydney = rule("AEST-10AEDT,M10.1.0,M4.1.0/3");
        let october = days_from_civil(2023, 10, 1);
        let april = days_from_civil(2023, 4, 2);
        assert_eq!(sydney.moment(local(october, 2, 15)), 1_696_090_500);
        assert_eq!(sydney.moment(local(april, 2, 30)), 1_680_366_600);
        assert_eq!(sydney.moment(local(april, 1, 45)), 1_680_360_300);
    }

    /// Builds a TZif file of the given version: UTC+1 until 1000, UTC+2 until
    /// 2000, then UTC-3, all with `footer`.
    fn file(version: u8, footer: &str) -> Vec<u8> {
        let mut out = Vec::new();
        for width in if version == 0 { &[4][..] } else { &[4, 8] } {
            out.extend_from_slice(b"TZif");
            out.push(version);
            out.extend_from_slice(&[0; 15]);
            for count in [0u32, 0, 1, 2, 3, 4] {
                out.extend_from_slice(&count.to_be_bytes());
            }
            for time in [1000i64, 2000] {
                out.extend_from_slice(&time.to_be_bytes()[8 - width..]);
            }
            out.extend_from_slice(&[1, 2]);
            for (seconds, daylight) in [(3600i32, 0), (7200, 1), (-10800, 0)] {
                out.extend_from_slice(&seconds.to_be_bytes());
                out.extend_from_slice(&[daylight, 0]);
            }
            out.extend_from_slice(b"ABC\0");
            out.extend_from_slice(&vec![0; width + 4]); // a leap second
        }
        if version != 0 {
            out.extend_from_slice(footer.as_bytes());
        }
        out
    }

    #[test]
    fn zone_files() {
        for (version, footer, last) in [
            (0, "", "-0300"),
            (b'2', "\n\n", "-0300"),
            (b'3', "\nXYZ-4\n", "+0400"),
        ] {
            let zone = Zone::parse_file(&file(version, footer)).unwrap();
            let got = [-5, 999, 1000, 1999, 2000, 1_700_000_000].map(|t| text(&zone, t));
            let expected = ["+0100", "+0100", "+0200", "+0200", last, last];
            assert_eq!(got, expected, "version {version}");
            assert!(zone.at(1000).daylight && !zone.at(999).daylight);
        }
        // Damaged files are refused, wherever they end.
        let whole = file(b'2', "\nXYZ-4\n");
        for len in 0..whole.len() {
            assert_eq!(Zone::parse_file(&whole[..len]), None, "{len} bytes");
        }
        // A type that is not there; counts beyond all bounds.
        let mut bad = file(0, "");
        bad[44 + 8] = 9;
        assert_eq!(Zone::parse_file(&bad), None);
        let mut bad = file(0, "");
        bad[32] = 0xff;
        assert_eq!(Zone::parse_file(&bad), None);
    }

    #[test]
    fn settings() {
        let dir = std::env::temp_dir().join(alloc::format!("puregit-tz-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("Some")).unwrap();
        std::fs::write(dir.join("Some/Where"), file(b'2', "\nXYZ-4\n")).unwrap();
        std::fs::write(dir.join("text"), "not a zone").unwrap();
        let path = dir.to_str().unwrap();
        let zone = |tz: &str| text(&Zone::from_settings(Some(tz), Some(path)), 1_700_000_000);
        assert_eq!(zone("Some/Where"), "+0400");
        assert_eq!(zone(":Some/Where"), "+0400");
        assert_eq!(
            zone(&alloc::format!(":{}", dir.join("Some/Where").display())),
            "+0400"
        );
        assert_eq!(zone(":EST5"), "-0500");
        for utc in ["", ":", "Some", "text", "Some/Where ", "/dev/zero"] {
            assert_eq!(zone(utc), "+0000", "{utc:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
