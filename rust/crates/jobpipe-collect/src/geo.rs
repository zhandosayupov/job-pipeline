//! Country names and ISO3 codes to ISO 3166-1 alpha-2 (`services/geo.py`). Unknown stays None: no guessing from city
//! names.

use jobpipe_core::pystr::strip;

/// alpha-2, English name, alpha-3
const COUNTRIES: &[(&str, &str, &str)] = &[
    ("KZ", "kazakhstan", "kaz"),
    ("AM", "armenia", "arm"),
    ("KG", "kyrgyzstan", "kgz"),
    ("RU", "russia", "rus"),
    ("BY", "belarus", "blr"),
    ("GE", "georgia", "geo"),
    ("RS", "serbia", "srb"),
    ("UZ", "uzbekistan", "uzb"),
    ("AE", "united arab emirates", "are"),
    ("CY", "cyprus", "cyp"),
    ("SG", "singapore", "sgp"),
    ("JP", "japan", "jpn"),
    ("HK", "hong kong", "hkg"),
    ("CN", "china", "chn"),
    ("IN", "india", "ind"),
    ("GB", "united kingdom", "gbr"),
    ("IE", "ireland", "irl"),
    ("NL", "netherlands", "nld"),
    ("DE", "germany", "deu"),
    ("CH", "switzerland", "che"),
    ("FR", "france", "fra"),
    ("ES", "spain", "esp"),
    ("PT", "portugal", "prt"),
    ("IT", "italy", "ita"),
    ("AT", "austria", "aut"),
    ("BE", "belgium", "bel"),
    ("LU", "luxembourg", "lux"),
    ("DK", "denmark", "dnk"),
    ("SE", "sweden", "swe"),
    ("NO", "norway", "nor"),
    ("FI", "finland", "fin"),
    ("PL", "poland", "pol"),
    ("CZ", "czechia", "cze"),
    ("RO", "romania", "rou"),
    ("BG", "bulgaria", "bgr"),
    ("GR", "greece", "grc"),
    ("HU", "hungary", "hun"),
    ("EE", "estonia", "est"),
    ("LT", "lithuania", "ltu"),
    ("LV", "latvia", "lva"),
    ("MT", "malta", "mlt"),
    ("IL", "israel", "isr"),
    ("TR", "turkey", "tur"),
    ("US", "united states", "usa"),
    ("CA", "canada", "can"),
    ("AU", "australia", "aus"),
    ("NZ", "new zealand", "nzl"),
    ("BR", "brazil", "bra"),
    ("MX", "mexico", "mex"),
    ("AR", "argentina", "arg"),
];

const ALIASES: &[(&str, &str)] = &[
    ("uk", "GB"),
    ("england", "GB"),
    ("usa", "US"),
    ("u.s.", "US"),
    ("united states of america", "US"),
    ("uae", "AE"),
    ("czech republic", "CZ"),
    ("the netherlands", "NL"),
    ("holland", "NL"),
    ("türkiye", "TR"),
    ("казахстан", "KZ"),
    ("армения", "AM"),
    ("кыргызстан", "KG"),
    ("киргизия", "KG"),
    ("россия", "RU"),
    ("беларусь", "BY"),
    ("грузия", "GE"),
    ("сербия", "RS"),
    ("оаэ", "AE"),
    ("кипр", "CY"),
    ("германия", "DE"),
    ("нидерланды", "NL"),
    ("великобритания", "GB"),
];

pub fn to_iso2(value: Option<&str>) -> Option<&'static str> {
    let v = strip(value?).to_lowercase();
    let country = COUNTRIES
        .iter()
        .find(|(iso2, name, iso3)| v == *name || v == *iso3 || iso2.to_lowercase() == v);
    country
        .map(|c| c.0)
        .or_else(|| ALIASES.iter().find(|(name, _)| v == *name).map(|a| a.1))
}

/// The last comma-separated part, if it names a country: `Amsterdam, Netherlands` -> `NL`.
pub fn country_from_location(location: Option<&str>) -> Option<&'static str> {
    to_iso2(location?.rsplit(',').next())
}
