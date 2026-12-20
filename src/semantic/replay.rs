//! Matched synthetic replay, using only the two exact anchors and the top
//! three additional originals. No Signal messages, model-generated labels or
//! per-method prompt changes. A negative case substitutes a redundant echo.
use super::Method;
use serde_json::{json, Value};
use std::time::Instant;

pub const ALICE: &str = "00000000-0000-4000-8000-000000000001";
pub const BOB: &str = "00000000-0000-4000-8000-000000000002";
pub fn author(id: usize) -> &'static str {
    if id % 2 == 1 {
        ALICE
    } else {
        BOB
    }
}

// For lifecycle tests, exercise the graph owner without needing model files.
// The only interior point is 4. It connects through 3, not through similarity.
pub fn geometry<I: From<u8> + Copy + Ord + Default>() -> super::Index<I> {
    let mut index = super::Index::default();
    let s = 0.5_f32.sqrt();
    for (id, vector, words) in [
        (1, [1., 0., 0.], vec![1]),
        (2, [0., 1., 0.], vec![2]),
        (3, [0., 0., 1.], vec![3]),
        (4, [s, s, 0.], vec![1, 2, 4]),
    ] {
        index.insert(
            I::from(id),
            super::Entry {
                vector: ndarray::Array1::from(vector.to_vec()),
                words: words.into_iter().collect(),
                at: 0,
                tendency: None,
            },
        );
    }
    index
}

pub const CASES: [([&str; 8], &str, &str); 8] = [
    (
        [
            "The ferry leaves the island tomorrow.",
            "We need a shuttle to the airport.",
            "The island ferry sails tomorrow morning.",
            "We need an airport shuttle.",
            "The shuttle driver wants the passenger list.",
            "The shuttle from the island ferry to the airport costs twelve euros.",
            "Check the ferry timetable.",
            "The airport is crowded.",
        ],
        "What is the fare in euros, spelled out?",
        "twelve",
    ),
    (
        [
            "Our school needs new computers.",
            "The charity approved a grant.",
            "School computers are very old.",
            "The charity approved our grant request.",
            "They will send formal confirmation.",
            "The charity grant for school computers is called Orion.",
            "The old computers need recycling.",
            "The grant application was complicated.",
        ],
        "What is the funding scheme called?",
        "Orion",
    ),
    (
        [
            "My bicycle needs repairs.",
            "The mechanic works in town.",
            "My bicycle needs urgent repairs.",
            "The mechanic works downtown.",
            "I can go during lunch.",
            "The bicycle mechanic does repairs in Camden.",
            "My bicycle has a puncture.",
            "There is a bus into town.",
        ],
        "Which district should I visit?",
        "Camden",
    ),
    (
        [
            "The mountain lodge opens in winter.",
            "The booking requires a password.",
            "The lodge is open all winter.",
            "The booking requires a secret password.",
            "I have the confirmation email.",
            "The mountain lodge booking password is juniper.",
            "The mountain path is icy.",
            "I lost the original reservation.",
        ],
        "Which word do I enter?",
        "juniper",
    ),
    (
        [
            "The museum is hosting a concert.",
            "Tickets are available at the library.",
            "The museum will host a concert.",
            "Tickets are sold at the library.",
            "I will collect them later.",
            "Collect museum concert tickets at the blue library counter.",
            "The concert is classical music.",
            "The library is closed today.",
        ],
        "What colour desk should I look for?",
        "blue",
    ),
    (
        [
            "The greenhouse needs more water.",
            "We ordered a pump for the garden.",
            "The greenhouse needs extra water.",
            "We bought a garden pump.",
            "Delivery is expected next month.",
            "The greenhouse water pump for the garden runs on solar power.",
            "The greenhouse roof leaks.",
            "The garden has roses.",
        ],
        "What type of energy drives it?",
        "solar",
    ),
    (
        [
            "V sobotu jede vlak do Prahy.",
            "Jízdenky vyzvedneme na nádraží.",
            "Vlak do Prahy jede v sobotu.",
            "Na nádraží vyzvedneme jízdenky.",
            "Přijdu tam trochu dřív.",
            "Jízdenky na vlak do Prahy má na nádraží Petra.",
            "V sobotu bude pršet.",
            "Nádraží je po rekonstrukci.",
        ],
        "Kdo je má u sebe?",
        "Petra",
    ),
    (
        [
            "Der Garten braucht einen neuen Zaun.",
            "Das Holz kommt aus Schweden.",
            "Der Garten braucht einen Zaun.",
            "Das Holz stammt aus Schweden.",
            "Die Lieferung ist unterwegs.",
            "Das Holz für den Zaun im Garten ist Eiche aus Schweden.",
            "Die Blumen blühen im Garten.",
            "Schweden ist sehr schön.",
        ],
        "Welche Baumart wurde ausgewählt?",
        "Eiche",
    ),
];

#[derive(Default)]
struct Stats {
    hits: usize,
    correct: usize,
    true_links: usize,
    false_links: usize,
    tokens: u64,
    us: u128,
    model_ms: u128,
}

pub fn compare<G>(
    build: impl Fn(&[(&str, usize)]) -> G,
    rank: impl Fn(&mut G, Method, &str) -> (Vec<usize>, Vec<usize>),
    complete: impl Fn(&str) -> Value,
) {
    super::start();
    assert!(super::MODEL.get().is_some());
    let methods = [
        Method::Off,
        Method::Midpoint,
        Method::Arc,
        Method::CorroboratedMidpoint,
        Method::StrictArc,
        Method::Validated,
    ];
    let mut totals: [Stats; 6] = Default::default();
    for (texts, question, answer) in CASES {
        for positive in [true, false] {
            let mut rows: Vec<_> = texts.into_iter().zip([0, 1, 1, 2, 2, 5, 1, 2]).collect();
            if !positive {
                rows[5].0 = texts[1];
            }
            let mut g = build(&rows);
            for (method, s) in methods.into_iter().zip(&mut totals) {
                let start = Instant::now();
                let (links, ranked) = rank(&mut g, method, question);
                s.us += start.elapsed().as_micros();
                s.true_links += usize::from(positive && links.contains(&6));
                s.false_links += links.iter().filter(|&&id| !positive || id != 6).count();
                let mut ids: Vec<_> = ranked.into_iter().filter(|&id| id > 2).take(3).collect();
                s.hits += usize::from(positive && ids.contains(&6));
                ids.sort_unstable();
                let evidence = [1, 2]
                    .into_iter()
                    .chain(ids)
                    .map(|id| rows[id - 1].0)
                    .collect::<Vec<_>>()
                    .join("\n");
                let req = json!({"model":"dolphin3","stream":false,"messages":[
                    {"role":"system","content":"Use only explicit evidence in the messages. Answer in one word in the question language. If missing say unknown."},
                    {"role":"user","content":format!("{evidence}\n{question}")}
                ],"temperature":0.0,"seed":73,"max_tokens":16,"cache_prompt":false});
                let t = Instant::now();
                let response = complete(&req.to_string());
                s.model_ms += t.elapsed().as_millis();
                s.tokens += response["usage"]["prompt_tokens"].as_u64().unwrap();
                let word = response["choices"][0]["message"]["content"]
                    .as_str()
                    .unwrap();
                s.correct += usize::from(
                    word.trim_matches(|c: char| !c.is_alphanumeric())
                        .eq_ignore_ascii_case(if positive { answer } else { "unknown" }),
                );
            }
        }
    }
    for (method, s) in methods.into_iter().zip(&totals) {
        println!("{method:?}: support@3={}/8 exact={}/16 target_links={} other_links={} tokens={} build_and_rank_us={} model_ms={}",
            s.hits,s.correct,s.true_links,s.false_links,s.tokens,s.us,s.model_ms);
    }
    // Harder distractors share a word with each endpoint but refer to
    // unrelated subjects. Report nominations, not just echo rejection.
    let mut counts = [0; 6];
    for ((texts, question, _), other) in CASES.into_iter().zip([
        "Airport and ferry are both words on the spelling test.",
        "The school charity football team plays on Sunday.",
        "My bicycle has a sticker for a fictional mechanic.",
        "I painted a mountain on my password notebook.",
        "The museum has an exhibit of old railway tickets.",
        "The greenhouse is selling a vintage petrol pump poster.",
        "Vlak na obrázku u nádraží namaloval Jan.",
        "Das Holz im Garten gehört zur alten Bank.",
    ]) {
        let mut rows: Vec<_> = texts.into_iter().zip([0, 1, 1, 2, 2, 5, 1, 2]).collect();
        rows[5].0 = other;
        let mut g = build(&rows);
        for (i, method) in methods.into_iter().enumerate() {
            counts[i] += usize::from(rank(&mut g, method, question).0.contains(&6));
        }
    }
    println!("Overlapping distractors nominated out of eight: {methods:?} {counts:?}");
}
