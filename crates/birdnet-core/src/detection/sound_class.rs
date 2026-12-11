//! Labels that name a sound rather than a taxon (MMP-04, ACC-18).
//!
//! The classifiers' vocabularies are not taxa only. BirdNET V2.4 carries
//! `Dog`, `Engine`, `Siren` and five more besides its three human classes;
//! Perch v2 carries 198 `AudioSet` sound classes (`Speech`, `Engine`, `Crow`,
//! `Rain`, …) beside its species. Such a label is evidence about the
//! recording, which the noise and privacy filters use, and never a species: a
//! row named `Engine` would sit in the species list, the life list and every
//! count of richness, and be posted to `BirdWeather` with the station's
//! location. The detection daemon therefore never emits one as a detection.
//! The maintainer chose this over BirdNET-Pi's behaviour, which stores any
//! label over `CONFIDENCE` that passes its lists (`scripts/utils/analysis.py`
//! at `88985a3`), on 2026-11-23.
//!
//! The list is named, not inferred: "no space in the scientific name" would
//! also catch BirdNET+ V3.0's genus-level taxa (`Acris`, `Bufo`). A test holds
//! it to the bundled label files.

use crate::detection::privacy::names_a_human;

/// Scientific names of the non-taxon classes: every row of Perch v2's labels
/// whose scientific name has no space (198), and V2.4's eight named sounds.
///
/// Matched without regard to case. None is a scientific name in V3.0's labels
/// (`BirdNET+_V3.0-preview3_Global_11K_Labels.csv`, checked 2026-11-23).
pub const SOUND_CLASSES: &[&str] = &[
    "Accelerating_and_revving_and_vroom",
    "Accordion",
    "Acoustic_guitar",
    "Aircraft",
    "Alarm",
    "Animal",
    "Applause",
    "Bark",
    "Bass_drum",
    "Bass_guitar",
    "Bathtub_(filling_or_washing)",
    "Bell",
    "Bicycle",
    "Bicycle_bell",
    "Boat_and_Water_vehicle",
    "Boiling",
    "Boom",
    "Bowed_string_instrument",
    "Brass_instrument",
    "Breathing",
    "Burping_and_eructation",
    "Bus",
    "Buzz",
    "Camera",
    "Car",
    "Car_passing_by",
    "Cat",
    "Chatter",
    "Cheering",
    "Chewing_and_mastication",
    "Chicken_and_rooster",
    "Child_speech_and_kid_speaking",
    "Chime",
    "Chink_and_clink",
    "Chirp_and_tweet",
    "Chuckle_and_chortle",
    "Church_bell",
    "Clapping",
    "Clock",
    "Coin_(dropping)",
    "Computer_keyboard",
    "Conversation",
    "Cough",
    "Cowbell",
    "Crack",
    "Crackle",
    "Crash_cymbal",
    "Cricket",
    "Crow",
    "Crowd",
    "Crumpling_and_crinkling",
    "Crushing",
    "Crying_and_sobbing",
    "Cupboard_open_or_close",
    "Cutlery_and_silverware",
    "Cymbal",
    "Dishes_and_pots_and_pans",
    "Dog",
    "Domestic_animals_and_pets",
    "Domestic_sounds_and_home_sounds",
    "Door",
    "Doorbell",
    "Drawer_open_or_close",
    "Drill",
    "Drip",
    "Drum",
    "Drum_kit",
    "Electric_guitar",
    "Engine",
    "Engine_starting",
    "Environmental",
    "Explosion",
    "Fart",
    "Female_singing",
    "Female_speech_and_woman_speaking",
    "Fill_(with_liquid)",
    "Finger_snapping",
    "Fire",
    "Fireworks",
    "Fixed-wing_aircraft_and_airplane",
    "Fowl",
    "Frog",
    "Frying_(food)",
    "Gasp",
    "Giggle",
    "Glass",
    "Glockenspiel",
    "Gong",
    "Growling",
    "Guitar",
    "Gull_and_seagull",
    "Gun",
    "Gunshot_and_gunfire",
    "Gurgling",
    "Hammer",
    "Hands",
    "Harmonica",
    "Harp",
    "Hi-hat",
    "Hiss",
    "Human_group_actions",
    "Human_voice",
    "Idling",
    "Insect",
    "Keyboard_(musical)",
    "Keys_jangling",
    "Knock",
    "Laughter",
    "Liquid",
    "Livestock_and_farm_animals_and_working_animals",
    "Male_singing",
    "Male_speech_and_man_speaking",
    "Mallet_percussion",
    "Marimba_and_xylophone",
    "Mechanical_fan",
    "Mechanisms",
    "Meow",
    "Microwave_oven",
    "Motor_vehicle_(road)",
    "Motorcycle",
    "Music",
    "Musical_instrument",
    "Noise",
    "Ocean",
    "Organ",
    "Packing_tape_and_duct_tape",
    "Percussion",
    "Piano",
    "Plucked_string_instrument",
    "Pour",
    "Power tools",
    "Power_tool",
    "Printer",
    "Purr",
    "Race_car_and_auto_racing",
    "Rail_transport",
    "Rain",
    "Raindrop",
    "Ratchet_and_pawl",
    "Rattle",
    "Rattle_(instrument)",
    "Respiratory_sounds",
    "Ringtone",
    "Run",
    "Sawing",
    "Scissors",
    "Scratching_(performance_technique)",
    "Screaming",
    "Screech",
    "Shatter",
    "Shout",
    "Sigh",
    "Singing",
    "Sink_(filling_or_washing)",
    "Siren",
    "Skateboard",
    "Slam",
    "Sliding_door",
    "Snare_drum",
    "Sneeze",
    "Speech",
    "Speech_synthesizer",
    "Splash_and_splatter",
    "Squeak",
    "Stream",
    "Strum",
    "Subway_and_metro_and_underground",
    "Tabla",
    "Tambourine",
    "Tap",
    "Tearing",
    "Telephone",
    "Thump_and_thud",
    "Thunder",
    "Thunderstorm",
    "Tick",
    "Tick-tock",
    "Toilet_flush",
    "Tools",
    "Traffic_noise_and_roadway_noise",
    "Train",
    "Trickle_and_dribble",
    "Truck",
    "Trumpet",
    "Typewriter",
    "Typing",
    "Vehicle",
    "Vehicle_horn_and_car_horn_and_honking",
    "Walk_and_footsteps",
    "Water",
    "Water_tap_and_faucet",
    "Waves_and_surf",
    "Whispering",
    "Whoosh_and_swoosh_and_swish",
    "Wild_animals",
    "Wind",
    "Wind_chime",
    "Wind_instrument_and_woodwind_instrument",
    "Wood",
    "Writing",
    "Yell",
    "Zipper_(clothing)",
];

/// Additional non-animal sound class names shipped in downloaded
/// `BirdNET+ V3.0.1` label CSVs that are not present in the bundled V2.4 or
/// Perch v2 label files. Kept separate from [`SOUND_CLASSES`] so the bundled
/// label parity test remains exact, while [`is_sound_class`] and
/// [`is_sound_label`] still catch them even without `taxon_group` metadata.
const V3_SOUND_CLASSES: &[&str] = &[
    "Boat",
    "Chainsaw",
    "Motor vehicle",
    "Power tool",
    "Vehicle horn",
];

/// Whether a taxonomic group / class column names a non-animal sound category
/// (`BirdNET+ V3.0.1` labels use `Anthropogenic`, `Geophony`, and `Music`).
#[must_use]
pub fn is_non_animal_taxon_group(class: Option<&str>) -> bool {
    class.is_some_and(|c| {
        let c = c.trim();
        c.eq_ignore_ascii_case("Anthropogenic")
            || c.eq_ignore_ascii_case("Geophony")
            || c.eq_ignore_ascii_case("Music")
    })
}

/// If `class` names a non-avian biological animal class (e.g. `Mammalia`,
/// `Amphibia`, `Insecta`, `Reptilia`, `Actinopterygii`, `Arachnida`), return
/// the trimmed class name.
///
/// Returns `None` for `Aves`, empty/missing metadata (e.g. BirdNET V2.4
/// stations without taxonomy columns, which are treated as avian), and
/// non-animal sound groups (`Anthropogenic`, `Geophony`, `Music`).
#[must_use]
pub fn is_non_avian_wildlife_class(class: Option<&str>) -> Option<&str> {
    let trimmed = class?.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("Aves")
        || is_non_animal_taxon_group(Some(trimmed))
    {
        return None;
    }
    Some(trimmed)
}

/// Whether a label names a sound or a person rather than a taxon: one of
/// [`SOUND_CLASSES`], a `BirdNET+ V3.0.1` sound class, or a human class
/// ([`names_a_human`]).
#[must_use]
pub fn is_sound_class(scientific_name: &str, common_name: &str) -> bool {
    let sci = scientific_name.trim();
    names_a_human(sci, common_name)
        || SOUND_CLASSES
            .iter()
            .chain(V3_SOUND_CLASSES.iter())
            .any(|class| class.eq_ignore_ascii_case(sci))
}

/// Like [`is_sound_class`], also checking the label's `class` / `taxon_group`.
///
/// Ensures `BirdNET+ V3.0.1`'s `Anthropogenic`, `Geophony`, and `Music` entries
/// are excluded even if new sound names are added in future releases.
#[must_use]
pub fn is_sound_label(label: &crate::inference::labels::SpeciesLabel) -> bool {
    is_non_animal_taxon_group(label.class.as_deref())
        || is_sound_class(&label.scientific_name, &label.common_name)
}
