use crate::{Action, Cell, Kind, Model, Rows};
use chrono::{Datelike, Duration, Local, NaiveDate, Timelike};

/// Weather glyph (Material Design Icons) for wttr.in's condition emoji, and
/// the reading without it. Clear skies get a moon at night.
pub fn weather(text: &str, night: bool) -> (&'static str, String) {
    const MAP: &[(&str, &str, &str)] = &[
        // emoji, day, night
        ("⛈", "\u{f067e}", "\u{f067e}"),
        ("🌩", "\u{f0593}", "\u{f0593}"),
        ("🌧", "\u{f0596}", "\u{f0596}"),
        ("🌦", "\u{f0597}", "\u{f0597}"),
        ("🌨", "\u{f0598}", "\u{f0598}"),
        ("❄", "\u{f0f36}", "\u{f0f36}"),
        ("🌫", "\u{f0591}", "\u{f0591}"),
        ("⛅", "\u{f0595}", "\u{f0f31}"),
        ("🌤", "\u{f0595}", "\u{f0f31}"),
        ("☁", "\u{f0590}", "\u{f0590}"),
        ("☀", "\u{f0599}", "\u{f0594}"),
        ("✨", "\u{f0599}", "\u{f0594}"),
    ];
    let (icon, rest) = MAP
        .iter()
        .find_map(|(e, day, n)| {
            text.find(e).map(|i| {
                (
                    if night { *n } else { *day },
                    text[i + e.len()..].to_owned(),
                )
            })
        })
        .unwrap_or((
            if night { "\u{f0594}" } else { "\u{f0599}" },
            text.to_owned(),
        ));
    // Drop the emoji's variation selector and spacing.
    let rest = rest.trim_start_matches(['\u{fe0f}', ' ']).trim().to_owned();
    (icon, rest)
}

pub fn today() -> NaiveDate {
    Local::now().date_naive()
}

pub fn month(date: NaiveDate, offset: i32) -> NaiveDate {
    let index = date.year() * 12 + date.month0() as i32 + offset;
    NaiveDate::from_ymd_opt(index.div_euclid(12), index.rem_euclid(12) as u32 + 1, 1)
        .unwrap_or(date)
}
fn grid(date: NaiveDate, sunday: bool) -> impl Iterator<Item = NaiveDate> {
    let first = month(date, 0);
    let offset = if sunday {
        first.weekday().num_days_from_sunday()
    } else {
        first.weekday().num_days_from_monday()
    };
    let start = first - Duration::days(offset.into());
    (0..42).map(move |i| start + Duration::days(i))
}
pub fn rows(m: &Model, rows: &mut Rows) {
    let d = m.month;
    let sunday = m.settings()["date_format"] == "mdy";
    rows.push(vec![
        Cell::icon("\u{f0141}", Action::Month(-1)),
        Cell::button(format!("\u{f00ed}  {}", d.format("%B %Y")), Action::Today).kind(Kind::Month),
        Cell::icon("\u{f0142}", Action::Month(1)),
    ]);
    let names = if sunday {
        ["Su", "Mo", "Tu", "We", "Th", "Fr", "Sa"]
    } else {
        ["Mo", "Tu", "We", "Th", "Fr", "Sa", "Su"]
    };
    rows.push(
        names
            .into_iter()
            .map(|n| Cell::label(n).kind(Kind::Day(true)))
            .collect(),
    );
    let dates: Vec<_> = grid(d, sunday).collect();
    for week in dates.chunks(7) {
        if week.iter().all(|x| x.month() != d.month()) {
            break;
        }
        rows.push(
            week.iter()
                .map(|x| {
                    let mut c = Cell::label(if x.month() == d.month() {
                        x.day().to_string()
                    } else {
                        String::new()
                    })
                    .kind(Kind::Day(false));
                    c.active = *x == today();
                    c
                })
                .collect(),
        );
    }
    if m.weather_enabled() {
        let w = &m.data["weather"];
        rows.section("Weather");
        let hour = Local::now().hour();
        let (icon, sub) = match w["text"].as_str() {
            Some(t) => weather(t, !(6..19).contains(&hour)),
            None => (
                "\u{f0599}",
                w["error"].as_str().unwrap_or("Updating…").to_owned(),
            ),
        };
        rows.push(vec![Cell::label(m.string("quick", "weatherCity")).kind(
            Kind::Item {
                icon: icon.into(),
                sub,
            },
        )]);
    }
    if d != month(today(), 0) {
        rows.push(vec![Cell::button("Today", Action::Today)
            .kind(Kind::Chip("\u{f00f6}".into()))
            .fixed(96.)]);
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn weather_conditions_map_to_icons() {
        assert_eq!(weather("☀️ +25°C", false), ("\u{f0599}", "+25°C".into()));
        assert_eq!(weather("☀️ +18°C", true).0, "\u{f0594}");
        assert_eq!(weather("🌧 +12°C", false).0, "\u{f0596}");
        assert_eq!(weather("⛈  +20°C", false).0, "\u{f067e}");
        assert_eq!(weather("❄️ -2°C", false), ("\u{f0f36}", "-2°C".into()));
        assert_eq!(weather("⛅️ +21°C", true).0, "\u{f0f31}");
        assert_eq!(weather("+30°C", false).1, "+30°C");
    }
    #[test]
    fn leap_and_week_origin() {
        let feb = NaiveDate::from_ymd_opt(2024, 2, 1).unwrap();
        assert_eq!(grid(feb, false).next().unwrap().day(), 29);
        assert_eq!(grid(feb, true).next().unwrap().day(), 28);
        assert_eq!(grid(feb, true).filter(|d| d.month() == 2).count(), 29);
        assert_eq!(
            month(NaiveDate::from_ymd_opt(2024, 12, 30).unwrap(), 1).to_string(),
            "2025-01-01"
        );
    }
    #[test]
    fn year_wrap_backwards_and_century_leap_rules() {
        let jan = NaiveDate::from_ymd_opt(2025, 1, 15).unwrap();
        assert_eq!(month(jan, -1).to_string(), "2024-12-01");
        assert_eq!(month(jan, -13).to_string(), "2023-12-01");
        assert_eq!(month(jan, 24).to_string(), "2027-01-01");
        let feb = |y| NaiveDate::from_ymd_opt(y, 2, 1).unwrap();
        let days = |y| grid(feb(y), false).filter(|d| d.month() == 2).count();
        assert_eq!((days(2000), days(2100), days(2023)), (29, 28, 28));
        // Every grid starts on the configured first weekday.
        for offset in 0..24 {
            let d = month(jan, offset);
            assert_eq!(
                grid(d, false).next().unwrap().weekday(),
                chrono::Weekday::Mon
            );
            assert_eq!(
                grid(d, true).next().unwrap().weekday(),
                chrono::Weekday::Sun
            );
            assert!(grid(d, true).any(|x| x == d));
        }
    }
}
