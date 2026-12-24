use std::{cell::RefCell, collections::HashMap, rc::Rc};

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime, Timelike};
use icu_datetime::{
    DateTimeFormatterPreferences, FixedCalendarDateTimeFormatter,
    fieldsets::{
        self,
        enums::{
            CalendarPeriodFieldSet, CompositeDateTimeFieldSet, DateAndTimeFieldSet, DateFieldSet,
            TimeFieldSet,
        },
    },
    input::{Date, DateTime, Time},
    options::YearStyle,
    preferences::HourCycle,
};
use icu_locale_core::Locale;

const WITHOUT_CLDR_DATES: &[&str] = &["bo", "ff", "ht", "la", "lg", "ln", "mg", "ny", "sn", "yi"];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Style {
    Weekday,
    Month,
    MonthDay,
    MonthYear,
    Date,
    NumericDate,
    WeekdayMonthDay,
    Time,
    MonthDayTime,
    DateTime,
    NumericDateTimeWithSeconds,
}

type Formatter = FixedCalendarDateTimeFormatter<icu_calendar::Gregorian, CompositeDateTimeFieldSet>;

type Key = (&'static str, Style, bool);

thread_local! {
    static FORMATTERS: RefCell<HashMap<Key, Option<Rc<Formatter>>>> = RefCell::new(HashMap::new());
}

pub fn format_locale(locale: &str) -> &'static str {
    let locale = super::resolve_display_locale(locale);
    if WITHOUT_CLDR_DATES.contains(&locale) {
        super::SOURCE_LOCALE
    } else {
        locale
    }
}

pub fn format(locale: &str, at: NaiveDateTime, style: Style, use_24_hour_time: bool) -> String {
    let locale = format_locale(locale);
    let Some(formatter) = formatter(locale, style, use_24_hour_time) else {
        return at.format("%Y-%m-%d %H:%M").to_string();
    };
    let Some(input) = input(at) else {
        return at.format("%Y-%m-%d %H:%M").to_string();
    };
    let text = formatter
        .format(&input)
        .to_string()
        .replace('\u{202f}', " ");
    if !text.starts_with('\u{200f}') && text.chars().any(is_right_to_left) {
        format!("\u{200f}{text}")
    } else {
        text
    }
}

fn is_right_to_left(character: char) -> bool {
    matches!(
        u32::from(character),
        0x0590..=0x08FF | 0x200F | 0xFB1D..=0xFDFF | 0xFE70..=0xFEFF
    )
}

pub fn date(locale: &str, day: NaiveDate, style: Style) -> String {
    format(locale, day.and_time(NaiveTime::MIN), style, false)
}

pub fn time(locale: &str, at: NaiveTime, use_24_hour_time: bool) -> String {
    format(
        locale,
        NaiveDate::default().and_time(at),
        Style::Time,
        use_24_hour_time,
    )
}

pub fn weekday(locale: &str, weekday: chrono::Weekday) -> String {
    let sunday = NaiveDate::from_ymd_opt(2026, 1, 4).unwrap_or_default();
    date(
        locale,
        sunday + chrono::Days::new(u64::from(weekday.num_days_from_sunday())),
        Style::Weekday,
    )
}

fn input(at: NaiveDateTime) -> Option<DateTime<icu_calendar::Gregorian>> {
    let month = u8::try_from(at.month()).ok()?;
    let day = u8::try_from(at.day()).ok()?;
    let hour = u8::try_from(at.hour()).ok()?;
    let minute = u8::try_from(at.minute()).ok()?;
    let second = u8::try_from(at.second().min(59)).ok()?;
    Some(DateTime {
        date: Date::try_new_gregorian(at.year(), month, day).ok()?,
        time: Time::try_new(hour, minute, second, 0).ok()?,
    })
}

fn formatter(locale: &'static str, style: Style, use_24_hour_time: bool) -> Option<Rc<Formatter>> {
    FORMATTERS.with(|cache| {
        cache
            .borrow_mut()
            .entry((locale, style, use_24_hour_time))
            .or_insert_with(|| build(locale, style, use_24_hour_time).map(Rc::new))
            .clone()
    })
}

fn build(locale: &str, style: Style, use_24_hour_time: bool) -> Option<Formatter> {
    let tag = match locale {
        "tl" => "fil",
        other => other,
    };
    let locale = tag.parse::<Locale>().ok()?;
    let mut preferences = DateTimeFormatterPreferences::from(&locale);
    preferences.hour_cycle = Some(if use_24_hour_time {
        HourCycle::Clock24
    } else {
        HourCycle::Clock12
    });
    Formatter::try_new(preferences, field_set(style)).ok()
}

fn field_set(style: Style) -> CompositeDateTimeFieldSet {
    use CompositeDateTimeFieldSet as Set;
    match style {
        Style::Weekday => Set::Date(DateFieldSet::E(fieldsets::E::short())),
        Style::Month => Set::CalendarPeriod(CalendarPeriodFieldSet::M(fieldsets::M::medium())),
        Style::MonthDay => Set::Date(DateFieldSet::MD(fieldsets::MD::medium())),
        Style::MonthYear => Set::CalendarPeriod(CalendarPeriodFieldSet::YM(fieldsets::YM::long())),
        Style::Date => Set::Date(DateFieldSet::YMD(fieldsets::YMD::medium())),
        Style::NumericDate => Set::Date(DateFieldSet::YMD(
            fieldsets::YMD::short().with_year_style(YearStyle::Full),
        )),
        Style::WeekdayMonthDay => Set::Date(DateFieldSet::MDE(fieldsets::MDE::long())),
        Style::Time => Set::Time(TimeFieldSet::T(fieldsets::T::hm())),
        Style::MonthDayTime => Set::DateTime(DateAndTimeFieldSet::MDT(
            fieldsets::MD::medium().with_time_hm(),
        )),
        Style::DateTime => Set::DateTime(DateAndTimeFieldSet::YMDT(
            fieldsets::YMD::medium().with_time_hm(),
        )),
        Style::NumericDateTimeWithSeconds => Set::DateTime(DateAndTimeFieldSet::YMDT(
            fieldsets::YMD::short()
                .with_year_style(YearStyle::Full)
                .with_time_hms(),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(hour: u32, minute: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 22)
            .unwrap()
            .and_hms_opt(hour, minute, 0)
            .unwrap()
    }

    #[test]
    fn english_matches_the_previous_strftime_output() {
        let day = at(17, 22).date();
        assert_eq!(time("en", at(17, 22).time(), false), "5:22 PM");
        assert_eq!(time("en", at(0, 5).time(), false), "12:05 AM");
        assert_eq!(time("en", at(12, 0).time(), false), "12:00 PM");
        assert_eq!(time("en", at(0, 5).time(), true), "00:05");
        assert_eq!(date("en", day, Style::MonthDay), "Dec 22");
        assert_eq!(date("en", day, Style::Date), "Dec 22, 2026");
        assert_eq!(date("en", day, Style::NumericDate), "12/22/2026");
        assert_eq!(
            date("en", day, Style::WeekdayMonthDay),
            "Tuesday, December 22"
        );
        assert_eq!(date("en", day, Style::MonthYear), "December 2026");
        assert_eq!(date("en", day, Style::Month), "Dec");
        assert_eq!(weekday("en", chrono::Weekday::Sun), "Sun");
        assert_eq!(weekday("en", chrono::Weekday::Sat), "Sat");
    }

    #[test]
    fn day_periods_months_and_weekdays_follow_the_display_locale() {
        let day = at(17, 22).date();
        let cases = [
            (
                "ko",
                "오후 5:22",
                "오전 12:05",
                "12월 22일",
                "2026년 12월",
                "화",
            ),
            (
                "ja",
                "午後5:22",
                "午前12:05",
                "12月22日",
                "2026年12月",
                "火",
            ),
            (
                "zh",
                "下午5:22",
                "上午12:05",
                "12月22日",
                "2026年12月",
                "周二",
            ),
            (
                "ru",
                "5:22 PM",
                "12:05 AM",
                "22 дек.",
                "декабрь 2026 г.",
                "вт",
            ),
            (
                "de",
                "5:22 PM",
                "12:05 AM",
                "22. Dez.",
                "Dezember 2026",
                "Di",
            ),
            (
                "ar",
                "\u{200f}5:22 م",
                "\u{200f}12:05 ص",
                "\u{200f}22 ديسمبر",
                "\u{200f}ديسمبر 2026",
                "\u{200f}الثلاثاء",
            ),
            (
                "he",
                "5:22 PM",
                "12:05 AM",
                "\u{200f}22 בדצמ׳",
                "\u{200f}דצמבר 2026",
                "\u{200f}יום ג׳",
            ),
            (
                "fa",
                "\u{200f}۵:۲۲ ب.ظ.",
                "\u{200f}۱۲:۰۵ ق.ظ.",
                "\u{200f}۲۲ دسامبر",
                "\u{200f}دسامبر ۲۰۲۶",
                "\u{200f}سه‌شنبه",
            ),
            ("hi", "5:22 pm", "12:05 am", "22 दिस॰", "दिसंबर 2026", "मंगल"),
            (
                "th",
                "5:22 PM",
                "12:05 AM",
                "22 ธ.ค.",
                "ธันวาคม ค.ศ. 2026",
                "อังคาร",
            ),
        ];
        for (locale, evening, midnight, month_day, month_year, weekday_name) in cases {
            assert_eq!(time(locale, at(17, 22).time(), false), evening, "{locale}");
            assert_eq!(time(locale, at(0, 5).time(), false), midnight, "{locale}");
            assert_eq!(date(locale, day, Style::MonthDay), month_day, "{locale}");
            assert_eq!(date(locale, day, Style::MonthYear), month_year, "{locale}");
            assert_eq!(date(locale, day, Style::Weekday), weekday_name, "{locale}");
        }
    }

    #[test]
    fn numeric_right_to_left_dates_start_with_a_direction_mark() {
        let day = at(0, 0).date();
        assert_eq!(
            date("ar", day, Style::Date),
            "\u{200f}22\u{200f}/12\u{200f}/2026"
        );
        assert_eq!(date("en", day, Style::Date), "Dec 22, 2026");
    }

    #[test]
    fn the_explicit_clock_choice_wins_over_the_locale_default() {
        assert_eq!(time("ko", at(17, 22).time(), true), "17:22");
        assert_eq!(time("ja", at(0, 5).time(), true), "0:05");
        assert_eq!(time("de", at(17, 22).time(), true), "17:22");
        assert_eq!(time("ko", at(12, 0).time(), false), "오후 12:00");
    }

    #[test]
    fn only_locales_without_cldr_dates_fall_back_to_english() {
        for locale in super::super::SUPPORTED_DISPLAY_LOCALES {
            let without = WITHOUT_CLDR_DATES.contains(locale);
            let tag = if *locale == "tl" { "fil" } else { locale };
            let raw = build(tag, Style::MonthYear, false)
                .and_then(|formatter| Some(formatter.format(&input(at(0, 0))?).to_string()));
            let undetermined = build("und", Style::MonthYear, false)
                .and_then(|formatter| Some(formatter.format(&input(at(0, 0))?).to_string()));
            assert_eq!(raw == undetermined, without, "{locale}: {raw:?}");
            let expected = if without { "en" } else { *locale };
            assert_eq!(format_locale(locale), expected);
        }
    }
}
