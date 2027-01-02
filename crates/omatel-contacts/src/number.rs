// SPDX-License-Identifier: GPL-3.0-or-later
//! Phone numbers: E.164 normalization and display through the
//! `phonenumber` crate (a libphonenumber port, Apache-2.0, compatible with
//! GPL-3.0), and a loose match for numbers that don't parse, the way
//! Android's PhoneNumberUtils.compare falls back to trailing digits.

use phonenumber::country;
use phonenumber::Mode;

/// The region used for numbers written without a country code. From
/// `OMATEL_REGION`, else the locale (`LC_ALL`, `LC_TELEPHONE`, `LANG`:
/// `en_GB.UTF-8` gives GB), else the time zone's country (`Europe/Athens`
/// gives GR), else US. A `LANG` of `en_US` doesn't count: the phones are
/// installed with it wherever they are used.
pub fn default_region() -> String {
    if let Ok(r) = std::env::var("OMATEL_REGION") {
        if r.len() == 2 {
            return r.to_ascii_uppercase();
        }
    }
    let var = |name: &str| std::env::var(name).unwrap_or_default();
    pick_region(
        &var("LC_ALL"),
        &var("LC_TELEPHONE"),
        &var("LANG"),
        region_from_system_zone,
    )
}

fn pick_region(
    lc_all: &str,
    lc_telephone: &str,
    lang: &str,
    zone: impl FnOnce() -> Option<String>,
) -> String {
    region_from_locale(lc_all)
        .or_else(|| region_from_locale(lc_telephone))
        .or_else(|| region_from_locale(lang).filter(|r| r != "US"))
        .or_else(zone)
        .unwrap_or_else(|| "US".into())
}

/// The country of the system's time zone (the `/etc/localtime` link).
fn region_from_system_zone() -> Option<String> {
    let link = std::fs::read_link("/etc/localtime").ok()?;
    let (_, zone) = link.to_str()?.split_once("zoneinfo/")?;
    let read = |name: &str| std::fs::read_to_string(format!("/usr/share/zoneinfo/{name}")).ok();
    region_from_zone_tab(&read("zone.tab")?, zone)
        .or_else(|| region_from_old_zone(&read("tzdata.zi")?, &read("zone1970.tab")?, zone))
}

/// The country of an older zone name that `zone.tab` leaves out
/// (`Europe/Kiev`, `Asia/Calcutta`): the zone it links to in `tzdata.zi`, if
/// `zone1970.tab` lists only one country for that. Links also join zones
/// across borders (`Atlantic/Jan_Mayen` is a link to `Europe/Berlin`), so
/// with more than one country the answer is None, as it is for a name
/// without a slash (`EET` is a link to `Europe/Athens`; `Japan` is left out
/// with it).
fn region_from_old_zone(links: &str, tab: &str, zone: &str) -> Option<String> {
    if !zone.contains('/') {
        return None;
    }
    let target = links.lines().find_map(|l| {
        let mut fields = l.split_ascii_whitespace();
        (fields.next()? == "L").then_some(())?;
        let target = fields.next()?;
        (fields.next()? == zone).then_some(target)
    })?;
    region_from_zone_tab(tab, target).filter(|countries| !countries.contains(','))
}

/// A zone's country in tzdata's `zone.tab` (country, coordinates, zone and
/// an optional comment, separated by tabs). None for UTC and the like.
fn region_from_zone_tab(tab: &str, zone: &str) -> Option<String> {
    tab.lines().filter(|l| !l.starts_with('#')).find_map(|l| {
        let mut fields = l.split('\t');
        let country = fields.next()?;
        (fields.nth(1)? == zone).then(|| country.to_string())
    })
}

fn region_from_locale(locale: &str) -> Option<String> {
    let base = locale.split(['.', '@']).next()?;
    let (_, region) = base.split_once('_')?;
    (region.len() == 2 && region.chars().all(|c| c.is_ascii_alphabetic()))
        .then(|| region.to_ascii_uppercase())
}

fn country_id(region: &str) -> Option<country::Id> {
    region.parse().ok()
}

/// The prefixes that show or hide the caller's own number for one call
/// (3GPP TS 22.030): not part of the number that is called.
const CALLER_ID_PREFIXES: [&str; 2] = ["*31#", "#31#"];

/// The number without the `*31#` and `#31#` in front of it, however many
/// there are; as given when no number follows them.
fn without_caller_id_prefix(raw: &str) -> &str {
    let mut rest = raw.trim();
    while let Some(r) = CALLER_ID_PREFIXES.iter().find_map(|p| rest.strip_prefix(p)) {
        rest = r.trim_start();
    }
    if rest.starts_with(|c: char| c.is_ascii_digit() || matches!(c, '+' | '(')) {
        rest
    } else {
        raw
    }
}

/// Whether this is a service code (`*100#`, `*67...`), not a phone number
/// or a sender's name.
fn is_service_code(raw: &str) -> bool {
    raw.trim_start().starts_with(['*', '#']) && !raw.chars().any(char::is_alphabetic)
}

/// Keep what a dial string may hold: digits, a + at the start or after a
/// service code's * or #, * and #, and the post-dial pause (`,`) and wait
/// (`;`) characters.
pub fn sanitize_dial_string(raw: &str) -> String {
    let mut out = String::new();
    for c in raw.chars() {
        match c {
            '0'..='9' | '*' | '#' | ',' | ';' => out.push(c),
            '+' if out.is_empty() || (is_service_code(&out) && out.ends_with(['*', '#'])) => {
                out.push(c)
            }
            'p' | 'P' => out.push(','),
            'w' | 'W' => out.push(';'),
            _ => {}
        }
    }
    out
}

/// The number without its post-dial part: "+12025550100,123" -> "+12025550100".
pub fn dial_part(s: &str) -> (&str, &str) {
    match s.find([',', ';']) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    }
}

/// The most digits a number can have to be taken for a short code.
const MAX_SHORT_CODE: usize = 6;

/// E.164 form ("+12025550100") of a number, or None when it doesn't parse
/// as a phone number (a short code, an alphanumeric sender). Up to six
/// digits without a country code are a short code unless they are a valid
/// number in the region: some countries have national numbers that short.
/// A caller ID prefix is left out; any other service code is no number.
pub fn to_e164(raw: &str, region: &str) -> Option<String> {
    let raw = without_caller_id_prefix(raw);
    if is_service_code(raw) {
        return None;
    }
    let digits = raw.chars().filter(|c| c.is_ascii_digit()).count();
    if !(5..=17).contains(&digits) || raw.chars().any(|c| c.is_alphabetic()) {
        return None;
    }
    let n = phonenumber::parse(country_id(region), raw).ok()?;
    let international = n.code().source() == country::Source::Plus;
    if digits <= MAX_SHORT_CODE && !international && !n.is_valid() {
        return None;
    }
    let s = n.format().mode(Mode::E164).to_string();
    (s.len() > 4).then_some(s)
}

/// The key a conversation or call-log entry is stored under: E.164 when
/// the number parses, otherwise the sender as given (short codes and
/// alphanumeric senders), trimmed. Without a caller ID prefix, so that a
/// call with a hidden number is listed with the others.
pub fn normalize(raw: &str, region: &str) -> String {
    let raw = without_caller_id_prefix(raw);
    to_e164(raw, region).unwrap_or_else(|| {
        let t = raw.trim();
        if t.chars().any(|c| c.is_alphabetic()) {
            t.to_string()
        } else {
            t.chars()
                .filter(|c| c.is_ascii_digit() || matches!(c, '+' | '*' | '#'))
                .collect()
        }
    })
}

/// A number for people to read: national format for the home region,
/// international otherwise; as given when it doesn't parse or starts with
/// a service code, so that a caller ID prefix stays in sight.
pub fn display(raw: &str, region: &str) -> String {
    if is_service_code(raw) {
        return raw.trim().to_string();
    }
    let Some(e164) = to_e164(raw, region) else {
        return raw.trim().to_string();
    };
    match phonenumber::parse(None, &e164) {
        Ok(n) => {
            let home = n.country().id() == country_id(region);
            n.format()
                .mode(if home {
                    Mode::National
                } else {
                    Mode::International
                })
                .to_string()
        }
        Err(_) => raw.trim().to_string(),
    }
}

/// The trailing digits used for the loose match.
const MIN_MATCH: usize = 7;

/// Whether two numbers name the same line: equal E.164 forms, or, when
/// either doesn't parse, the same last seven or more digits.
pub fn same_number(a: &str, b: &str, region: &str) -> bool {
    if let (Some(x), Some(y)) = (to_e164(a, region), to_e164(b, region)) {
        return x == y;
    }
    let (a, b) = (without_caller_id_prefix(a), without_caller_id_prefix(b));
    if is_service_code(a) || is_service_code(b) {
        return sanitize_dial_string(a) == sanitize_dial_string(b);
    }
    let da: Vec<char> = a.chars().filter(char::is_ascii_digit).collect();
    let db: Vec<char> = b.chars().filter(char::is_ascii_digit).collect();
    if da.is_empty() || db.is_empty() {
        return a.trim().eq_ignore_ascii_case(b.trim());
    }
    if da.len() < MIN_MATCH || db.len() < MIN_MATCH {
        return da == db;
    }
    let n = da.len().min(db.len());
    da[da.len() - n..] == db[db.len() - n..]
}

/// The loose lookup key: the last seven digits.
pub fn tail_key(raw: &str) -> String {
    let raw = without_caller_id_prefix(raw);
    let d: Vec<char> = raw.chars().filter(char::is_ascii_digit).collect();
    d[d.len().saturating_sub(MIN_MATCH)..].iter().collect()
}

/// The numbers that always count as emergency numbers (3GPP TS 22.101
/// §10.1.1: 112 and 911 always, and without a SIM also these).
pub const FIXED_EMERGENCY: &[&str] = &["112", "911", "000", "08", "110", "118", "119", "999"];

/// North America's codes that hide (`*67`) or show (`*82`) the caller's own
/// number for one call.
const NANP_CALLER_ID_PREFIXES: [&str; 2] = ["*67", "*82"];

/// What follows the first prefix of a dial string: a caller ID prefix, or a
/// single +, * or #, which can't hide a number either (`##31#112`).
fn after_prefix(dial: &str) -> Option<&str> {
    // `*67*number#` forwards calls when busy (3GPP TS 22.030).
    if dial.starts_with("*67*") && dial_part(dial).0.trim_end().ends_with('#') {
        return None;
    }
    CALLER_ID_PREFIXES
        .iter()
        .chain(&NANP_CALLER_ID_PREFIXES)
        .chain(&["+", "*", "#"])
        .find_map(|p| dial.strip_prefix(p))
}

/// Whether a dial string is an emergency number, against the fixed list
/// and the modem's (SIM and network) list, also with caller ID prefixes
/// or a stray +, * or # in front.
pub fn is_emergency(dial: &str, modem_list: &[String]) -> bool {
    let listed = |number: &str| {
        let digits: String = number.chars().filter(char::is_ascii_digit).collect();
        FIXED_EMERGENCY.contains(&digits.as_str())
            || modem_list
                .iter()
                .any(|e| !digits.is_empty() && e.trim().trim_start_matches('+') == digits)
    };
    // The prefixes come in any order: look again after each one.
    let mut rest = dial.trim_start();
    loop {
        if listed(dial_part(rest).0) {
            return true;
        }
        match after_prefix(rest) {
            Some(r) => rest = r.trim_start(),
            None => return false,
        }
    }
}

/// The letters on each dialpad key (ITU E.161).
pub fn t9_digit(c: char) -> Option<char> {
    let c = c.to_ascii_lowercase();
    Some(match c {
        '0'..='9' => c,
        'a'..='c' => '2',
        'd'..='f' => '3',
        'g'..='i' => '4',
        'j'..='l' => '5',
        'm'..='o' => '6',
        'p'..='s' => '7',
        't'..='v' => '8',
        'w'..='z' => '9',
        _ => return fold_accent(c).and_then(t9_digit),
    })
}

fn fold_accent(c: char) -> Option<char> {
    Some(match c {
        'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'À' | 'Á' | 'Â' | 'Ã' | 'Ä' | 'Å' => 'a',
        'ç' | 'Ç' => 'c',
        'è' | 'é' | 'ê' | 'ë' | 'È' | 'É' | 'Ê' | 'Ë' => 'e',
        'ì' | 'í' | 'î' | 'ï' | 'Ì' | 'Í' | 'Î' | 'Ï' => 'i',
        'ñ' | 'Ñ' => 'n',
        'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'Ò' | 'Ó' | 'Ô' | 'Õ' | 'Ö' | 'Ø' => 'o',
        'ù' | 'ú' | 'û' | 'ü' | 'Ù' | 'Ú' | 'Û' | 'Ü' => 'u',
        'ý' | 'ÿ' | 'Ý' => 'y',
        'ß' => 's',
        _ => return None,
    })
}

/// The letters printed under a dialpad digit.
pub fn t9_letters(digit: char) -> &'static str {
    match digit {
        '2' => "ABC",
        '3' => "DEF",
        '4' => "GHI",
        '5' => "JKL",
        '6' => "MNO",
        '7' => "PQRS",
        '8' => "TUV",
        '9' => "WXYZ",
        '0' => "+",
        _ => "",
    }
}

/// How well dialpad digits match a name, smart-dial style: a prefix of
/// any word (scored by how early the word is) or of the initials. None
/// when it doesn't match. Lower is better.
pub fn t9_name_score(digits: &str, name: &str) -> Option<u32> {
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let words: Vec<String> = name
        .split(|c: char| c.is_whitespace() || c == '-' || c == '.')
        .filter(|w| !w.is_empty())
        .map(|w| w.chars().filter_map(t9_digit).collect())
        .collect();
    // A run of words: "jo sm" typed as 56 76 continues across words.
    for (i, _) in words.iter().enumerate() {
        let joined: String = words[i..].concat();
        if joined.starts_with(digits) {
            return Some(i as u32);
        }
    }
    let initials: String = words.iter().filter_map(|w| w.chars().next()).collect();
    if digits.len() >= 2 && initials.starts_with(digits) {
        return Some(10);
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn region_from_the_locale() {
        assert_eq!(region_from_locale("en_GB.UTF-8").as_deref(), Some("GB"));
        assert_eq!(region_from_locale("de_DE@euro").as_deref(), Some("DE"));
        assert_eq!(region_from_locale("C"), None);
        assert_eq!(region_from_locale("C.UTF-8"), None);
    }

    #[test]
    fn region_from_the_time_zone() {
        let tab = "#country-code\tcoordinates\tTZ\tcomments\n\
            GR\t+3758+02343\tEurope/Athens\n\
            US\t+404251-0740023\tAmerica/New_York\tEastern (most areas)\n";
        let region = |zone| region_from_zone_tab(tab, zone);
        assert_eq!(region("Europe/Athens").as_deref(), Some("GR"));
        assert_eq!(region("America/New_York").as_deref(), Some("US"));
        assert_eq!(region("UTC"), None);
        assert_eq!(region("Europe"), None);
    }

    #[test]
    fn region_from_an_older_zone_name() {
        let links =
            "# version 2026f\nR a 1916 o - Jun 14 23s 1 S\nZ Europe/Kyiv 2:2:4 - LMT 1880\n\
                     L Europe/Kyiv Europe/Kiev\nL Asia/Kolkata Asia/Calcutta\n\
                     L Europe/Berlin Atlantic/Jan_Mayen\n\
                     L Europe/Athens EET\nL Etc/UTC Etc/Zulu\n";
        let tab = "# comment\nUA\t+5026+03031\tEurope/Kyiv\tmost of Ukraine\n\
                   IN\t+2232+08822\tAsia/Kolkata\nGR\t+3758+02343\tEurope/Athens\n\
                   DE,DK,NO,SE,SJ\t+5230+01322\tEurope/Berlin\tmost of Germany\n";
        let region = |zone| region_from_old_zone(links, tab, zone);
        assert_eq!(region("Europe/Kiev").as_deref(), Some("UA"));
        assert_eq!(region("Asia/Calcutta").as_deref(), Some("IN"));
        // More than one country, no slash, no country, a current name, no link.
        for zone in [
            "Atlantic/Jan_Mayen",
            "EET",
            "Etc/Zulu",
            "Europe/Kyiv",
            "Mars/Base",
        ] {
            assert_eq!(region(zone), None, "{zone}");
        }
    }

    #[test]
    fn the_time_zone_only_replaces_the_installed_locale() {
        let pick = |all, tel, lang| pick_region(all, tel, lang, || Some("GR".into()));
        assert_eq!(pick("", "", "en_US.UTF-8"), "GR");
        assert_eq!(pick("", "", "C.UTF-8"), "GR");
        assert_eq!(pick("C", "", ""), "GR");
        assert_eq!(pick("", "", "en_GB.UTF-8"), "GB");
        assert_eq!(pick("", "en_US.UTF-8", "de_AT.UTF-8"), "US");
        assert_eq!(pick("fr_FR.UTF-8", "en_US.UTF-8", ""), "FR");
        assert_eq!(pick_region("", "", "en_US.UTF-8", || None), "US");
        assert_eq!(pick_region("", "", "", || None), "US");
    }

    /// The numbers are the examples in libphonenumber's metadata for GR.
    #[test]
    fn national_numbers_take_the_region() {
        assert_eq!(normalize("6912345678", "GR"), "+306912345678");
        assert_eq!(normalize("2123456789", "GR"), "+302123456789");
        assert_eq!(normalize("+12025550100", "GR"), "+12025550100");
    }

    #[test]
    fn e164_and_display() {
        assert_eq!(
            to_e164("(202) 555-0100", "US").as_deref(),
            Some("+12025550100")
        );
        assert_eq!(
            to_e164("+1 202 555 0100", "GB").as_deref(),
            Some("+12025550100")
        );
        assert_eq!(to_e164("ACME Bank", "US"), None);
        assert_eq!(to_e164("911", "US"), None);
        assert_eq!(display("+12025550100", "US"), "(202) 555-0100");
        assert_eq!(display("+12025550100", "GB"), "+1 202-555-0100");
        assert_eq!(display("ACME", "US"), "ACME");
    }

    #[test]
    fn normalize_keeps_short_codes_and_names() {
        assert_eq!(normalize("202-555-0100", "US"), "+12025550100");
        assert_eq!(normalize(" 7726 ", "US"), "7726");
        assert_eq!(normalize("ACME Bank", "US"), "ACME Bank");
    }

    #[test]
    fn a_short_code_is_kept_as_given() {
        for region in ["US", "CA", "GB", "GR", "FR", "IT", "IN", "SE", "AU", "NZ"] {
            for code in ["40404", "72227", "116117"] {
                assert_eq!(normalize(code, region), code, "{region}");
                assert_eq!(display(code, region), code, "{region}");
                assert_eq!(to_e164(code, region), None, "{region}");
            }
        }
        assert_eq!(normalize(" 404-04 ", "US"), "40404");
        assert!(same_number("40404", "404 04", "US"));
        assert!(!same_number("40404", "+140404", "US"));
    }

    /// Valid in libphonenumber's metadata for the region. The first six are
    /// its example numbers.
    #[test]
    fn short_national_numbers_keep_the_country_code() {
        for (raw, region, want) in [
            ("312345", "AD", "+376312345"),
            ("211234", "FO", "+298211234"),
            ("221234", "GL", "+299221234"),
            ("751234", "NC", "+687751234"),
            ("51234", "FK", "+50051234"),
            ("71234", "CK", "+68271234"),
            ("40404", "DE", "+4940404"),
            ("131114", "AU", "+61131114"),
        ] {
            assert_eq!(normalize(raw, region), want, "{region}");
            assert!(same_number(raw, want, region), "{region}");
        }
        // Written with the country code, it is left as it was.
        assert_eq!(normalize("+140404", "US"), "+140404");
        // More than six digits: as before, valid or not.
        assert_eq!(normalize("555-0100", "US"), "+15550100");
    }

    #[test]
    fn loose_match() {
        assert!(same_number("+12025550100", "(202) 555-0100", "US"));
        assert!(same_number("2025550100", "+1 202 555 0100", "US"));
        assert!(!same_number("+12025550100", "+12025550101", "US"));
        assert!(same_number("7726", "7726", "US"));
        assert!(!same_number("7726", "17726", "US"));
        assert!(same_number("ACME", "acme", "US"));
        assert_eq!(tail_key("+1 (202) 555-0100"), "5550100");
    }

    #[test]
    fn dial_strings() {
        assert_eq!(
            sanitize_dial_string("+1 (202) 555-0100 p 12#"),
            "+12025550100,12#"
        );
        assert_eq!(sanitize_dial_string("1+2"), "12");
        assert_eq!(dial_part("+12025550100,123"), ("+12025550100", ",123"));
    }

    #[test]
    fn a_caller_id_prefix_is_not_part_of_the_number() {
        for p in ["*31#", "#31#", " #31# "] {
            for region in ["US", "GR", "EG", "DE"] {
                let n = format!("{p}+1 202 555 0100");
                assert_eq!(normalize(&n, region), "+12025550100", "{region}");
                assert!(same_number(&n, "+12025550100", region), "{region}");
                assert!(!same_number(&n, "+12025550101", region), "{region}");
                assert_eq!(display(&n, region), n.trim(), "{region}");
            }
            assert_eq!(
                normalize(&format!("{p}(202) 555-0100"), "US"),
                "+12025550100"
            );
            for region in ["US", "GR", "EG"] {
                assert_eq!(normalize(&format!("{p}40404"), region), "40404", "{region}");
            }
        }
        assert_eq!(tail_key("*31#40404"), tail_key("40404"));
        // The modem gets it all, with the +.
        assert_eq!(
            sanitize_dial_string("#31# +1 202-555-0100,12#"),
            "#31#+12025550100,12#"
        );
        assert!(is_emergency("#31#112", &[]));
        assert!(is_emergency("*31#911,1", &[]));
        assert!(is_emergency("#31#117", &["117".into()]));
        assert!(!is_emergency("#31#+12025550100", &[]));
    }

    #[test]
    fn an_emergency_number_is_found_behind_prefixes_and_a_plus() {
        let sim = ["117".to_string(), "+118118".to_string()];
        for p in [
            "",
            "+",
            "#31#",
            "#31#+",
            "#31##31#",
            "*31##31#+",
            "#31# *31# #31# ",
            "+#31#",
            "*31#+#31#+",
        ] {
            for n in ["112", "911", "08", "112,1", "117", "118118"] {
                assert!(is_emergency(&format!("{p}{n}"), &sim), "{p}{n}");
            }
            for n in ["12025550100", "1120", "9", "116", "100#"] {
                assert!(!is_emergency(&format!("{p}{n}"), &sim), "{p}{n}");
            }
        }
        assert!(!is_emergency("#31##31#", &sim));
        assert!(!is_emergency("+", &sim));
    }

    #[test]
    fn an_emergency_number_is_found_behind_the_north_american_prefixes() {
        let sim = ["117".to_string(), "67300".to_string()];
        for p in [
            "##31#",
            "**31#",
            "*#31#",
            "*67",
            "*82",
            "*67 ",
            "*67+",
            "+*67",
            "#*67",
            "*67*82",
            "*82 *67 ",
            "*67#31#",
            "*67*31#",
            "#31#*67",
            "##31#*82+",
        ] {
            for n in ["112", "911", "08", "911,1", "117"] {
                assert!(is_emergency(&format!("{p}{n}"), &sim), "{p}{n}");
            }
            for n in ["12025550100", "9110", "9", "100#", ""] {
                assert!(!is_emergency(&format!("{p}{n}"), &sim), "{p}{n}");
            }
        }
        // Every sequence of up to three prefixes.
        let one = ["", "*31#", "#31#", "##31#", "*67", "*82", "+", "*", "#"];
        for a in one {
            for b in one {
                for c in one {
                    for n in ["911", "112,1"] {
                        let dial = format!("{a}{b}{c}{n}");
                        assert!(is_emergency(&dial, &[]), "{dial}");
                    }
                    let dial = format!("{a}{b}{c}2025550100");
                    assert!(!is_emergency(&dial, &[]), "{dial}");
                }
            }
        }
        // A number on the modem's list is found before a prefix is taken off.
        assert!(is_emergency("*67300", &sim));
        // Call forwarding when busy, not a hidden call.
        for code in ["*67*112#", "**67*112#", "*#67#", "##67#", "*67#"] {
            assert!(!is_emergency(code, &sim), "{code}");
        }
        // 67 and 82 mean this only behind a *.
        assert!(!is_emergency("67911", &sim));
        assert!(!is_emergency("#82911", &sim));
    }

    #[test]
    fn every_caller_id_prefix_is_left_out_of_the_number() {
        for p in ["#31##31#", "*31##31#", "#31# #31# *31#"] {
            let n = format!("{p}+12025550100");
            assert_eq!(normalize(&n, "US"), "+12025550100");
            assert!(same_number(&n, "+12025550100", "US"));
            assert_eq!(display(&n, "US"), n);
        }
        // No number behind them: kept as given.
        for code in ["#31##31#", "#31##31#*100#"] {
            assert_eq!(normalize(code, "US"), code);
        }
    }

    #[test]
    fn a_service_code_is_kept_as_given() {
        for region in ["US", "GR", "EG"] {
            for code in [
                "*100#",
                "*#06#",
                "*123*4567#",
                "*31#",
                "#31#",
                "*31#*100#",
                "*672025550100",
            ] {
                assert_eq!(to_e164(code, region), None, "{region}");
                assert_eq!(normalize(code, region), code, "{region}");
                assert_eq!(display(code, region), code, "{region}");
                assert!(same_number(code, code, region), "{region}");
            }
        }
        assert!(!same_number("*672025550100", "+12025550100", "US"));
        assert!(!same_number("*100#", "#100#", "US"));
        // A sender's name is not a code.
        assert!(!same_number("*ACME", "*Bank", "US"));
        assert!(same_number("*ACME", "*acme", "US"));
        assert_eq!(normalize("#Promo", "US"), "#Promo");
        assert_eq!(
            sanitize_dial_string("**21*+12025550100#"),
            "**21*+12025550100#"
        );
        // A # further on, as in an extension, is as before.
        assert_eq!(normalize("202-555-0100 #12", "US"), "+12025550100");
    }

    #[test]
    fn emergency_numbers() {
        assert!(is_emergency("911", &[]));
        assert!(is_emergency("112", &[]));
        assert!(is_emergency("999", &[]));
        assert!(is_emergency("911,1", &[]));
        assert!(!is_emergency("9110", &[]));
        assert!(!is_emergency("+12025550100", &[]));
        assert!(is_emergency("117", &["117".into()]));
        assert!(!is_emergency("", &[]));
    }

    #[test]
    fn smart_dial() {
        assert_eq!(t9_name_score("25", "Alex Example"), Some(0)); // "al"
        assert_eq!(t9_name_score("39", "Alex Example"), Some(1)); // "ex"
        assert_eq!(t9_name_score("23", "Alex Example"), Some(10)); // initials
        assert_eq!(t9_name_score("2539", "Alex Example"), Some(0)); // "alex" -> "alexe"
        assert_eq!(t9_name_score("8", "Alex Example"), None);
        assert_eq!(t9_name_score("96", "Zoë"), Some(0));
        assert_eq!(t9_letters('7'), "PQRS");
    }
}
