//! Offline place names for geohash cells, from a bundled GeoNames table
//! (cities over 15,000 people, CC BY 4.0; rebuilt by
//! `scripts/build-places.py`). Nothing leaves the machine: naming a cell or
//! finding a city by name never asks a web service where you are looking.

use backchat_nostr::geohash;
use std::collections::HashMap;
use std::io::Read;
use std::sync::{Mutex, OnceLock};

static TABLE: &[u8] = include_bytes!("../assets/places.tsv.z");

pub struct City {
    pub name: String,
    /// Lowercased name, the name without accents, and GeoNames' ASCII
    /// name ("zuerich"), for matching typed text.
    keys: [String; 3],
    pub lat: f64,
    pub lon: f64,
    country: usize,
    region: Option<usize>,
}

struct Places {
    /// (ISO code, name)
    countries: Vec<(String, String)>,
    regions: Vec<String>,
    /// Most populous first.
    cities: Vec<City>,
}

fn places() -> &'static Places {
    static PLACES: OnceLock<Places> = OnceLock::new();
    PLACES.get_or_init(|| {
        let mut text = String::new();
        let _ = flate2::read::ZlibDecoder::new(TABLE).read_to_string(&mut text);
        parse(&text)
    })
}

/// Load the table now (it is otherwise loaded on first use).
pub fn warm() {
    places();
}

fn parse(text: &str) -> Places {
    let mut places = Places { countries: Vec::new(), regions: Vec::new(), cities: Vec::new() };
    let mut country_ix: HashMap<String, usize> = HashMap::new();
    for line in text.lines() {
        let fields: Vec<&str> = line.split('\t').collect();
        match fields.as_slice() {
            ["C", code, name] => {
                country_ix.insert(code.to_string(), places.countries.len());
                places.countries.push((code.to_string(), name.to_string()));
            }
            ["R", name] => places.regions.push(name.to_string()),
            [name, ascii, lat, lon, cc, region, _pop] => {
                let (Ok(lat), Ok(lon)) = (lat.parse(), lon.parse()) else { continue };
                let Some(&country) = country_ix.get(*cc) else { continue };
                let ascii = if ascii.is_empty() { name } else { ascii };
                places.cities.push(City {
                    name: name.to_string(),
                    keys: [name.to_lowercase(), fold(&name.to_lowercase()), ascii.to_lowercase()],
                    lat,
                    lon,
                    country,
                    region: region.parse().ok(),
                });
            }
            _ => {}
        }
    }
    places
}

impl City {
    pub fn country(&self) -> &'static str {
        &places().countries[self.country].1
    }

    fn country_code(&self) -> &'static str {
        &places().countries[self.country].0
    }

    pub fn region(&self) -> Option<&'static str> {
        self.region.map(|r| places().regions[r].as_str())
    }

    /// "Paris, Île-de-France, France"
    pub fn label(&self) -> String {
        match self.region() {
            Some(region) if region != self.name => format!("{}, {region}, {}", self.name, self.country()),
            _ => format!("{}, {}", self.name, self.country()),
        }
    }

    /// The geohash cell of `len` characters around this city.
    pub fn cell(&self, len: usize) -> String {
        geohash::encode(self.lat, self.lon, len)
    }
}

/// A short name for what a cell covers: the country for the widest cells,
/// the region for province-sized ones, the biggest city inside otherwise,
/// and "near <city>" when no listed city falls inside. Cached per cell.
pub fn describe(cell: &str) -> Option<String> {
    static CACHE: OnceLock<Mutex<HashMap<String, Option<String>>>> = OnceLock::new();
    let cell = cell.to_lowercase();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(hit) = cache.lock().ok().and_then(|c| c.get(&cell).cloned()) {
        return hit;
    }
    let label = describe_uncached(&cell);
    if let Ok(mut cache) = cache.lock() {
        cache.insert(cell, label.clone());
    }
    label
}

fn describe_uncached(cell: &str) -> Option<String> {
    let (lat_lo, lat_hi, lon_lo, lon_hi) = geohash::decode_bounds(cell)?;
    let places = places();
    let inside = places
        .cities
        .iter()
        .find(|c| (lat_lo..=lat_hi).contains(&c.lat) && (lon_lo..=lon_hi).contains(&c.lon));
    if let Some(city) = inside {
        return Some(match cell.len() {
            0..=2 => city.country().to_string(),
            3 => match city.region() {
                Some(region) => format!("{region}, {}", city.country()),
                None => city.country().to_string(),
            },
            _ => match city.region() {
                Some(region) if region != city.name => {
                    format!("{}, {region}, {}", city.name, city.country_code())
                }
                _ => format!("{}, {}", city.name, city.country()),
            },
        });
    }
    if cell.len() <= 2 {
        return None;
    }
    // Nothing listed inside: name the closest city, if it is reasonably
    // close (within a cell's diagonal, and never more than 100 km).
    let (lat, lon) = ((lat_lo + lat_hi) / 2.0, (lon_lo + lon_hi) / 2.0);
    let reach = km(lat_lo, lon_lo, lat_hi, lon_hi).clamp(30.0, 100.0);
    places
        .cities
        .iter()
        .map(|c| (km(lat, lon, c.lat, c.lon), c))
        .filter(|(d, _)| *d <= reach)
        .min_by(|a, b| a.0.total_cmp(&b.0))
        .map(|(_, city)| format!("near {}, {}", city.name, city.country_code()))
}

/// Strip accents from Latin letters ("zürich" to "zurich"), so typing
/// without them still finds the place.
fn fold(text: &str) -> String {
    text.chars()
        .map(|c| match c {
            'à' | 'á' | 'â' | 'ã' | 'ä' | 'å' | 'ā' | 'ă' | 'ą' => 'a',
            'ç' | 'ć' | 'č' | 'ĉ' | 'ċ' => 'c',
            'ď' | 'đ' => 'd',
            'è' | 'é' | 'ê' | 'ë' | 'ē' | 'ė' | 'ę' | 'ě' => 'e',
            'ğ' | 'ĝ' | 'ġ' | 'ģ' => 'g',
            'ì' | 'í' | 'î' | 'ï' | 'ī' | 'į' | 'ı' => 'i',
            'ł' | 'ľ' | 'ļ' | 'ĺ' => 'l',
            'ñ' | 'ń' | 'ň' | 'ņ' => 'n',
            'ò' | 'ó' | 'ô' | 'õ' | 'ö' | 'ø' | 'ō' | 'ő' => 'o',
            'ř' | 'ŕ' => 'r',
            'ś' | 'š' | 'ş' | 'ș' => 's',
            'ť' | 'ţ' | 'ț' => 't',
            'ù' | 'ú' | 'û' | 'ü' | 'ū' | 'ů' | 'ű' | 'ų' => 'u',
            'ý' | 'ÿ' => 'y',
            'ź' | 'ż' | 'ž' => 'z',
            other => other,
        })
        .collect()
}

/// Equirectangular distance: plenty for "which city is closest".
fn km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let x = (lon2 - lon1).to_radians() * ((lat1 + lat2) / 2.0).to_radians().cos();
    let y = (lat2 - lat1).to_radians();
    (x * x + y * y).sqrt() * 6371.0
}

/// Cities matching typed text, most populous first: names starting with
/// it, then names with a word starting with it. "paris, us" or
/// "paris, texas" narrows by country code, country or region.
pub fn search(query: &str, limit: usize) -> Vec<&'static City> {
    let query = fold(&query.trim().to_lowercase());
    let (name, qualifier) = match query.split_once(',') {
        Some((name, qualifier)) => (name.trim().to_string(), Some(qualifier.trim().to_string())),
        None => (query.clone(), None),
    };
    if name.len() < 2 {
        return Vec::new();
    }
    let qualifies = |c: &City| -> bool {
        let Some(q) = qualifier.as_deref().filter(|q| !q.is_empty()) else { return true };
        c.country_code().eq_ignore_ascii_case(q)
            || c.country().to_lowercase().starts_with(q)
            || c.region().is_some_and(|r| r.to_lowercase().starts_with(q))
    };
    let cities = &places().cities;
    let starts = |c: &City| c.keys.iter().any(|k| k.starts_with(&name));
    let word_starts = |c: &City| {
        c.keys.iter().any(|k| {
            k.match_indices(&name)
                .any(|(i, _)| i > 0 && !k.as_bytes()[i - 1].is_ascii_alphanumeric())
        })
    };
    let mut out: Vec<&City> = cities.iter().filter(|c| starts(c) && qualifies(c)).take(limit).collect();
    if out.len() < limit {
        let more = cities
            .iter()
            .filter(|c| !starts(c) && word_starts(c) && qualifies(c))
            .take(limit - out.len());
        out.extend(more);
    }
    out
}

/// Level words accepted after a place name, with their cell length
/// (upstream's channel levels).
pub const LEVELS: [(&str, usize); 5] =
    [("region", 2), ("province", 4), ("city", 5), ("neighborhood", 6), ("block", 7)];

/// Split "paris city" into ("paris", 5). Without a level word, city level.
pub fn split_level(query: &str) -> (&str, usize) {
    let query = query.trim();
    if let Some((rest, last)) = query.rsplit_once(' ') {
        let last = last.to_lowercase();
        if let Some((_, len)) = LEVELS.iter().find(|(word, _)| *word == last) {
            return (rest.trim(), *len);
        }
    }
    (query, 5)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_loads_and_names_well_known_cells() {
        assert!(places().cities.len() > 30_000);
        // Central Paris, Manhattan, Sydney CBD at city level.
        assert!(describe("u09tv").unwrap().starts_with("Paris"), "{:?}", describe("u09tv"));
        assert!(describe("dr5ru").unwrap().contains("New York"), "{:?}", describe("dr5ru"));
        assert_eq!(describe("u0"), Some("France".into()));
        assert!(describe("not a cell").is_none());
    }

    #[test]
    fn search_finds_by_prefix_and_qualifier() {
        assert_eq!(search("tokyo", 3)[0].name, "Tokyo");
        assert_eq!(search("zurich", 1)[0].name, "Zürich");
        assert_eq!(search("paris, us", 1)[0].country(), "United States");
        assert!(search("york", 10).iter().any(|c| c.name == "New York City"));
        assert!(search("x", 5).is_empty());
    }

    #[test]
    fn level_words_split_off() {
        assert_eq!(split_level("paris"), ("paris", 5));
        assert_eq!(split_level("paris region"), ("paris", 2));
        assert_eq!(split_level("new york block"), ("new york", 7));
    }
}
