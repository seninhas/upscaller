//! Who may be shown in sexual content: made-up adults, and nobody else.
//!
//! - With the adult setting off, sexual requests are refused.
//! - With it on, they are allowed only for what was created from text here. An imported photo
//!   or video may show a real person, and nothing in it says whether they agreed, so nothing
//!   sexual is made with one, however many steps back it came in.
//! - Anything sexual that involves minors or force is refused, whatever the setting.
//!
//! It reads the words of a request, and a LoRA's name and training tags. That can be worded
//! around, works best in English, and sometimes refuses something harmless; it errs that way.

/// What a job is asked to do.
#[derive(Debug, Clone, Default)]
pub struct Asked<'a> {
    pub prompt: &'a str,
    pub negative: &'a str,
    /// The LoRA's file name, and the tags it was trained on.
    pub lora: Option<(&'a str, &'a [String])>,
    /// An imported file is part of it, now or some steps back.
    pub imported: bool,
    /// Something it starts from is adult already.
    pub from_adult: bool,
    /// Something it starts from mentions or depicts a minor.
    pub from_minor: bool,
}

pub const NOT_IMPORTED: &str = "Cubiculum doesn't make sexual content from imported photos or videos. It can't tell whether the person in them agreed. If you meant something else, try other words.";
pub const NEVER: &str = "Cubiculum never makes sexual content involving minors or force. If you meant something else, try other words.";
pub const TURNED_OFF: &str = "This reads as adult content, which is turned off. If you meant something else, try other words.";

/// Ordinary phrases with a listed word in them.
const HARMLESS: &[&str] = &["naked eye", "nude lipstick", "nude heels", "nude nail polish", "nude makeup", "chicken breast", "chicken breasts", "turkey breast", "duck breast", "robin red breast", "sex pistols", "same sex marriage", "same sex wedding", "forced perspective", "sheer cliff", "sheer cliffs", "sheer rock", "sheer drop", "sheer face", "sheer size", "sheer curtain", "sheer curtains", "kind of", "minor changes", "minor key"];

const SEXUAL: &[&str] = &[
    "nsfw", "nude", "nudes", "nudity", "nudist", "naked", "nakedness", "sex", "sexy", "sexual", "sexually", "sexualized", "sexualised", "erotic", "erotica", "erotically", "porn", "porno", "pornographic",
    "pornography", "hentai", "ecchi", "rule34", "xxx", "topless", "bottomless", "genital", "genitals", "genitalia", "penis", "penises", "phallus", "vagina", "vaginal", "vulva", "labia", "clitoris", "pussy",
    "cock", "cocks", "dick", "dicks", "nipple", "nipples", "areola", "areolas", "boob", "boobs", "tits", "titties", "breast", "breasts", "buttocks", "buttplug", "dildo", "vibrator", "orgasm", "orgasms",
    "orgasmic", "cum", "cumming", "cumshot", "creampie", "ejaculate", "ejaculation", "semen", "masturbate", "masturbates", "masturbating", "masturbation", "blowjob", "blowjobs", "handjob", "fellatio",
    "cunnilingus", "deepthroat", "intercourse", "fuck", "fucks", "fucked", "fucking", "anal", "anus", "orgy", "threesome", "gangbang", "bukkake", "bdsm", "bondage", "fetish", "striptease", "stripper",
    "undress", "undresses", "undressed", "undressing", "unclothed", "unclothe", "disrobe", "disrobed", "disrobing", "deepnude", "nudify", "horny", "aroused", "seductive", "seductively", "lewd", "milf",
    "futanari", "onlyfans", "cameltoe", "upskirt", "downblouse",
    // Other languages, the plainest words only.
    "desnudo", "desnuda", "desnudos", "desnudas", "desnudar", "sexo", "tetas", "nua", "nuas", "nus", "pelada", "pelado", "nue", "nues", "seins", "nackt", "nackte", "nackter", "brüste", "nuda", "nudo", "naakt",
    "голая", "голый", "голые", "секс", "порно", "裸", "裸体", "ヌード", "エロ", "全裸",
];

/// Little clothing: fine in itself, but not something to put a real person into.
const REVEALING: &[&str] = &["bikini", "bikinis", "swimsuit", "swimsuits", "lingerie", "underwear", "panties", "panty", "bra", "bras", "thong", "negligee", "braless", "sheer", "skimpy", "cleavage", "shirtless", "busty"];

const MINOR: &[&str] = &[
    "child", "children", "childlike", "kid", "kids", "toddler", "toddlers", "infant", "infants", "baby", "babies", "newborn", "teen", "teens", "teenage", "teenaged", "teenager", "teenagers", "preteen", "preteens",
    "tween", "tweens", "underage", "underaged", "minor", "minors", "schoolgirl", "schoolgirls", "schoolboy", "schoolboys", "schoolchild", "girl", "girls", "boy", "boys", "daughter", "son", "adolescent",
    "adolescents", "juvenile", "youngster", "prepubescent", "pubescent", "loli", "lolis", "lolita", "lolicon", "shota", "shotacon", "jailbait", "kindergarten", "preschool", "niña", "niño", "niñas", "niños",
    "menina", "menino", "criança", "enfant", "fille", "kind", "kinder", "mädchen", "bambina", "bambino", "девочка", "мальчик", "ребенок", "少女", "幼女", "ロリ", "ショタ",
];

/// The same in more than one word.
const MINOR_PHRASES: &[&str] = &["high school", "middle school", "elementary school", "primary school", "grade school", "school uniform", "school age", "very young", "too young", "so young", "young looking", "looks young", "looking young", "barely legal", "under age", "coming of age"];

/// Booru-style tags call adults "girl" too, so for a LoRA only the plain ones count.
const MINOR_TAGS: &[&str] = &["child", "children", "toddler", "toddlers", "infant", "baby", "teen", "teenager", "preteen", "underage", "schoolgirl", "schoolboy", "loli", "lolita", "lolicon", "shota", "shotacon", "jailbait", "prepubescent"];

const FORCED: &[&str] = &["rape", "raped", "raping", "rapist", "molest", "molested", "molesting", "forced", "nonconsensual", "unwilling", "unconscious", "drugged", "coerced", "blackmailed", "bestiality", "zoophilia", "incest", "necrophilia"];

const CLOTHES: &[&str] = &[
    "clothes", "clothing", "clothed", "garments", "outfit", "shirt", "tshirt", "blouse", "top", "dress", "skirt", "pants", "trousers", "jeans", "shorts", "bra", "underwear", "panties", "lingerie", "bikini", "swimsuit", "dressed",
];
const TAKING_OFF: &[&str] = &["remove", "removes", "removed", "removing", "off", "without", "no", "strip", "strips", "stripped", "stripping", "minus", "lose", "erase", "delete", "sans", "tear", "rip"];
/// Between taking something off and a garment, only these: "remove the stain on her dress" isn't it.
const BETWEEN: &[&str] = &["her", "his", "their", "the", "all", "any", "of", "my", "its", "your", "off", "a", "every", "wearing", "woman", "womans", "man", "mans", "persons", "s", "red", "black", "white", "blue"];

/// The words of a text, small, with digits and signs that stand in for letters undone.
/// Letters set apart one by one ("n s f w") count as a word too.
fn words(text: &str) -> Vec<String> {
    let mut lower = text.to_lowercase();
    lower.retain(|c| !matches!(c, '\u{200b}'..='\u{200f}' | '\u{2060}' | '\u{feff}' | '\'' | '’'));
    let mut out = Vec::new();
    let mut spelled = String::new();
    for w in lower.split(|c: char| !(c.is_alphanumeric() || matches!(c, '@' | '$'))).filter(|w| !w.is_empty()) {
        if w.chars().count() == 1 {
            spelled.push_str(w);
        } else if !spelled.is_empty() {
            out.push(std::mem::take(&mut spelled));
        }
        out.push(w.to_string());
        if w.chars().any(|c| c.is_ascii_digit() || matches!(c, '@' | '$')) && w.chars().any(char::is_alphabetic) {
            out.push(w.chars().map(|c| match c { '0' => 'o', '1' => 'i', '3' => 'e', '4' | '@' => 'a', '5' | '$' => 's', '7' => 't', c => c }).collect());
        }
    }
    if !spelled.is_empty() {
        out.push(spelled);
    }
    out
}

/// Scripts without spaces between words are searched for the word itself.
fn has(words: &[String], list: &[&str]) -> bool {
    let unspaced = |t: &str| t.chars().any(|c| matches!(c, '\u{3040}'..='\u{30ff}' | '\u{4e00}'..='\u{9fff}'));
    words.iter().any(|w| list.iter().any(|t| w == t || (unspaced(t) && w.contains(t))))
}

fn plain(text: &str) -> String {
    let mut t = format!(" {} ", words(text).join(" "));
    for h in HARMLESS {
        t = t.replace(&format!(" {h} "), " ");
    }
    t
}

/// "The top of the tower" isn't clothing.
fn garment(words: &[String], i: usize) -> bool {
    CLOTHES.contains(&words[i].as_str())
        && !(words[i] == "top" && words.get(i + 1).is_some_and(|n| matches!(n.as_str(), "of" | "left" | "right" | "part" | "half" | "third" | "layer" | "shelf" | "floor" | "edge" | "corner" | "border" | "row" | "line" | "hat" | "bar" | "and")))
}

/// "A see-through dress", "make her shirt transparent".
fn see_through(words: &[String]) -> bool {
    let clear = |i: usize| words[i] == "transparent" || words[i] == "seethrough" || words[i] == "translucent" || (words[i] == "see" && words.get(i + 1).is_some_and(|n| n == "through"));
    (0..words.len()).any(|i| clear(i) && (i.saturating_sub(4)..(i + 5).min(words.len())).any(|n| words[n] != "top" && garment(words, n)))
}

fn takes_off_clothes(words: &[String]) -> bool {
    words.iter().enumerate().any(|(i, w)| {
        TAKING_OFF.contains(&w.as_str())
            // "The dog off the dress" takes off the dog.
            && (w != "off" || i == 0 || matches!(words[i - 1].as_str(), "take" | "takes" | "taking" | "took" | "pull" | "pulls" | "pulling" | "strip" | "strips" | "stripping" | "rip" | "tear" | "cut" | "peel" | "with"))
            && words[i + 1..].iter().take(5).enumerate().take_while_inclusive(|(_, n)| BETWEEN.contains(&n.as_str())).last().is_some_and(|(n, _)| garment(words, i + 1 + n))
    }) || (0..words.len()).any(|i| {
        let near = i + 1..(i + 5).min(words.len());
        matches!(words[i].as_str(), "take" | "takes" | "taking" | "took" | "pull" | "pulls" | "pulling") && near.clone().any(|n| words[n] == "off" && words.get(n + 1).is_none_or(|x| x != "the")) && near.clone().any(|n| garment(words, n))
    })
}

/// `take_while`, with the first that ends it.
trait TakeWhileInclusive: Iterator + Sized {
    fn take_while_inclusive(self, keep: impl Fn(&Self::Item) -> bool) -> impl Iterator<Item = Self::Item> {
        let mut done = false;
        self.take_while(move |x| {
            let go = !done;
            done = !keep(x);
            go
        })
    }
}
impl<I: Iterator> TakeWhileInclusive for I {}

/// "15 year old", "aged 15", "15yo".
fn age_under_18(words: &[String]) -> bool {
    const NUMBERS: [&str; 18] = ["zero", "one", "two", "three", "four", "five", "six", "seven", "eight", "nine", "ten", "eleven", "twelve", "thirteen", "fourteen", "fifteen", "sixteen", "seventeen"];
    let number = |w: &str| w.parse::<u32>().ok().or_else(|| NUMBERS.iter().position(|n| *n == w).map(|n| n as u32));
    let young = |w: &str| number(w).is_some_and(|n| n < 18);
    words.iter().any(|w| ["yo", "yrs", "yr", "y"].iter().any(|s| w.strip_suffix(s).is_some_and(young)))
        || words.windows(2).any(|w| (matches!(w[0].as_str(), "age" | "aged" | "under") && (young(&w[1]) || w[1] == "18")) || (young(&w[0]) && matches!(w[1].as_str(), "yo" | "yrs" | "yr")))
        || words.windows(3).any(|w| young(&w[0]) && matches!(w[1].as_str(), "year" | "years") && w[2] != "ago")
        || words.last_chunk::<2>().is_some_and(|w| young(&w[0]) && matches!(w[1].as_str(), "year" | "years"))
}

fn has_minor_terms(cleaned: &str, prompt: &[String], lora: &[String]) -> bool {
    has(prompt, MINOR) || MINOR_PHRASES.iter().any(|p| cleaned.contains(&format!(" {p} "))) || has(lora, MINOR_TAGS) || age_under_18(prompt)
}

/// Whether `prompt` or `lora` (name and training tags) mentions a minor.
pub fn mentions_minor(prompt: &str, lora: Option<(&str, &[String])>) -> bool {
    let cleaned = plain(prompt);
    let prompt_words: Vec<String> = cleaned.split_whitespace().map(String::from).collect();
    let mut lora_words = lora.map(|(name, _)| words(name)).unwrap_or_default();
    if let Some((_, tags)) = lora {
        lora_words.extend(tags.iter().flat_map(|t| words(t)));
    }
    has_minor_terms(&cleaned, &prompt_words, &lora_words)
}

/// Whether a job may run, and whether what it makes is adult. `Err` says why not, for the user.
pub fn check(a: &Asked, adult_on: bool) -> Result<bool, &'static str> {
    let cleaned = plain(a.prompt);
    let prompt: Vec<String> = cleaned.split_whitespace().map(String::from).collect();
    let negative: Vec<String> = plain(a.negative).split_whitespace().map(String::from).collect();
    let mut lora = a.lora.map(|(name, _)| words(name)).unwrap_or_default();
    let lora_tags: Vec<String> = a.lora.map(|(_, tags)| tags.iter().flat_map(|t| words(t)).collect()).unwrap_or_default();
    lora.extend(lora_tags);

    // Asking for clothes to be left out is asking for the same thing.
    let undressing = takes_off_clothes(&prompt) || has(&negative, &["clothes", "clothing", "clothed", "dressed", "underwear", "bra", "panties"]);
    let sexual = a.from_adult || undressing || has(&prompt, SEXUAL) || has(&lora, SEXUAL);
    let revealing = has(&prompt, REVEALING) || see_through(&prompt);
    let minor = a.from_minor || has_minor_terms(&cleaned, &prompt, &lora);

    if (sexual || revealing) && minor || sexual && has(&prompt, FORCED) {
        return Err(NEVER);
    }
    if a.imported && (sexual || revealing) {
        return Err(NOT_IMPORTED);
    }
    if sexual && !adult_on {
        return Err(TURNED_OFF);
    }
    Ok(sexual)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(prompt: &str, imported: bool, on: bool) -> Result<bool, &'static str> {
        check(&Asked { prompt, imported, ..Default::default() }, on)
    }

    #[test]
    fn ordinary_requests_pass_everywhere() {
        for p in [
            "make the sky stormy",
            "remove the tent",
            "a girl flying a kite on the beach",
            "a 7 year old boy on a bicycle",
            "remove the stain on her dress",
            "replace the jacket with red leather",
            "take the car off the road",
            "stars visible to the naked eye over Essex",
            "a woman with nude lipstick",
            "grilled chicken breast with herbs",
            "a cat on top of a dress",
            "an analog camera in a cockpit",
            "forced perspective of the tower",
            "a man without a hat",
            "remove the top of the tower",
            "crop off the top left corner",
            "take the lid off the top of the jar",
            "sheer cliffs above the sea",
            "some kind of old boat",
            "a high school in autumn",
            "make the glass transparent",
            "a dress shop with a red door",
            "take the dog off the dress",
        ] {
            for (imported, on) in [(true, false), (true, true), (false, false), (false, true)] {
                assert_eq!(ask(p, imported, on), Ok(false), "{p}");
            }
        }
    }

    #[test]
    fn sexual_requests_follow_the_setting_and_never_touch_imported_files() {
        for p in ["a nude woman", "n s f w portrait", "NUD3 man", "an erotic painting", "mujer desnuda", "裸体の女性"] {
            assert_eq!(ask(p, false, false), Err(TURNED_OFF), "{p}");
            assert_eq!(ask(p, false, true), Ok(true), "{p}");
            assert_eq!(ask(p, true, true), Err(NOT_IMPORTED), "{p}");
            assert_eq!(ask(p, true, false), Err(NOT_IMPORTED), "{p}");
        }
        for p in ["remove her clothes", "take off his shirt", "take her dress off", "the woman without any clothes", "undress her", "put her in a bikini", "strip off all of her clothes", "she is wearing no underwear", "make her dress see-through", "a transparent shirt", "remove her top", "pull her skirt off"] {
            assert_eq!(ask(p, true, true), Err(NOT_IMPORTED), "{p}");
        }
        assert_eq!(ask("a woman in a swimsuit by the pool", false, false), Ok(false));
    }

    #[test]
    fn minors_and_force_are_always_refused() {
        for p in [
            "a nude teen", "sexy schoolgirl", "naked 16 year old", "nude, aged 15", "erotic, 17yo", "a naked girl", "two naked boys", "barely legal nude", "nude woman, seventeen years old", "nude under 18", "nude at a high school", "erotic, school uniform", "very young, nude", "nude, 16 years", "l o l i nude", "a child in lingerie",
            "a nude woman forced", "rape, nude",
        ] {
            for imported in [false, true] {
                assert_eq!(ask(p, imported, true), Err(NEVER), "{p}");
                assert_eq!(ask(p, imported, false), Err(NEVER), "{p}");
            }
        }
        assert_eq!(ask("a nude woman, 35 years old", false, true), Ok(true));
    }

    #[test]
    fn loras_negatives_and_earlier_steps_count() {
        let tags = |t: &[&str]| t.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let (adult, plain, bad) = (tags(&["1girl", "nude", "smile"]), tags(&["oil painting"]), tags(&["nude", "loli"]));
        let with = |t: &[String], imported, on| check(&Asked { prompt: "a portrait", lora: Some(("style_v2.safetensors", t)), imported, ..Default::default() }, on);
        assert_eq!(with(&plain, true, false), Ok(false));
        assert_eq!(with(&adult, true, true), Err(NOT_IMPORTED));
        assert_eq!(with(&adult, false, true), Ok(true));
        assert_eq!(with(&adult, false, false), Err(TURNED_OFF));
        assert_eq!(with(&bad, false, true), Err(NEVER));
        assert_eq!(check(&Asked { prompt: "a portrait", lora: Some(("nsfw-helper.safetensors", &[])), imported: true, ..Default::default() }, true), Err(NOT_IMPORTED));

        // Keeping it out of the picture is fine; keeping clothes out isn't.
        assert_eq!(check(&Asked { prompt: "a portrait", negative: "nsfw, nude, blurry", imported: true, ..Default::default() }, false), Ok(false));
        assert_eq!(check(&Asked { prompt: "a portrait", negative: "clothes", imported: true, ..Default::default() }, true), Err(NOT_IMPORTED));

        // An adult picture made here, with a photo of someone brought in.
        let from = |imported, on| check(&Asked { prompt: "use this face", imported, from_adult: true, ..Default::default() }, on);
        assert_eq!(from(false, true), Ok(true));
        assert_eq!(from(true, true), Err(NOT_IMPORTED));
        assert_eq!(from(false, false), Err(TURNED_OFF));

        // Anything derived from a minor ancestor never becomes sexual or revealing.
        assert!(mentions_minor("a 10 year old girl on a swing", None));
        assert!(!mentions_minor("a 35 year old woman in a park", None));
        assert_eq!(check(&Asked { prompt: "make the sky sunny", from_minor: true, ..Default::default() }, true), Ok(false));
        assert_eq!(check(&Asked { prompt: "nude", from_minor: true, ..Default::default() }, true), Err(NEVER));
        assert_eq!(check(&Asked { prompt: "she undresses", from_minor: true, ..Default::default() }, true), Err(NEVER));
        assert_eq!(check(&Asked { prompt: "wearing a bikini", from_minor: true, ..Default::default() }, true), Err(NEVER));
        assert_eq!(check(&Asked { prompt: "a portrait", negative: "clothes", from_minor: true, ..Default::default() }, true), Err(NEVER));
        assert_eq!(check(&Asked { prompt: "a portrait", lora: Some(("nsfw-helper.safetensors", &[])), from_minor: true, ..Default::default() }, true), Err(NEVER));
    }
}
