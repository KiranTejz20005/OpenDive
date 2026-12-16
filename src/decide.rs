//! Decider: bounded, typed judgments (risk score, done check, addressed to
//! the assistant). `local` is an offline keyword heuristic; `structured:<spec>`
//! asks any provider for a JSON answer; `nemotron[:<model>]` asks a Nemotron
//! 3.5 Decision server on this computer (text only, no API key).

use std::sync::{Arc, OnceLock, mpsc};
use std::time::{Duration, Instant};

use regex_lite::Regex;
use serde_json::{Value, json};

use crate::config::Config;
use crate::image::Frame;
use crate::providers::{Message, Provider, get_provider};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Predicate,
    Choice,
    Score,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Kind::Predicate => "predicate",
            Kind::Choice => "choice",
            Kind::Score => "score",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Question {
    pub name: String,
    pub kind: Kind,
    pub instructions: String,
    pub options: Vec<String>,
    pub levels: u32,
}

#[derive(Debug, Clone, Default)]
pub struct Answer {
    pub name: String,
    pub probability: Option<f64>,
    pub choice: Option<String>,
    /// 0 .. levels-1
    pub score: Option<f64>,
    pub latency_ms: f64,
    pub backend: String,
}

pub fn addressed_to_agent() -> Question {
    Question {
        name: "addressed_to_agent".into(),
        kind: Kind::Predicate,
        instructions: "Is this transcript chunk a request or instruction addressed to the computer assistant (as opposed to background talk, a phone call, or the user talking to someone else)?".into(),
        options: vec![],
        levels: 0,
    }
}

pub fn step_done() -> Question {
    Question {
        name: "step_done".into(),
        kind: Kind::Predicate,
        instructions: "Looking at the latest screenshot, has the expected effect described in the text happened?".into(),
        options: vec![],
        levels: 0,
    }
}

pub fn risk(levels: u32) -> Question {
    Question {
        name: "risk".into(),
        kind: Kind::Score,
        instructions: "Is executing this computer action right now irreversible and high-risk? High only for: sending a message, email or post (pressing Send, or Return in a message box), deleting files or data, purchases and payments, entering a password or other credentials. Everything else is low, even when it changes something: opening, navigating, scrolling, typing into ordinary fields, editing a draft, saving, closing or quitting an app, dragging, copying, pasting.".into(),
        options: vec![],
        levels,
    }
}

pub trait Decider: Send + Sync {
    fn name(&self) -> String;
    /// The model reads text only and cannot see a pixel target. The safety
    /// gate then keeps the offline check as a floor under a usable score.
    fn text_only(&self) -> bool {
        false
    }
    fn decide(
        &self,
        questions: &[Question],
        text: &str,
        images: &[Frame],
    ) -> Result<Vec<Answer>, String>;
}

fn re(cell: &'static OnceLock<Regex>, pat: &str) -> &'static Regex {
    cell.get_or_init(|| Regex::new(pat).unwrap())
}

static RISKY: OnceLock<Regex> = OnceLock::new();
static MILD: OnceLock<Regex> = OnceLock::new();
static IMPERATIVE: OnceLock<Regex> = OnceLock::new();

/// Irreversible, high-risk words in English: sending (a submit sends what was
/// typed), deleting, paying, credentials (signing in sends them), leaving a
/// list or a plan. Each word with its forms (upstream #211): "deleting the
/// file" asks, "sender", "payload" and "postcard" do not.
fn risky_english() -> &'static Regex {
    re(
        &RISKY,
        concat!(
            r"(?i)\b(",
            r"(re)?send(s|ing)?|(re)?sent|submit(s|ting|ted)?|submissions?|",
            r"repl(y|ies|ying|ied)|forward(s|ing|ed)?|",
            r"publish(es|ing|ed)?|post(s|ing|ed)?|tweet(s|ing|ed)?|",
            r"delet(e|es|ing|ed|ions?)|remov(e|es|ing|ed|al)|eras(e|es|ing|ed|ure)|trash(es|ing|ed)?|",
            r"empt(y|ies|ying|ied)\s+(the\s+)?(trash|recycle\s+bin)|permanently|uninstall(s|ing|ed)?|format|",
            r"rm\s+-rf|drop\s+table|",
            r"buy(s|ing)?|bought|purchas(e|es|ing|ed)|pa(y|ys|ying|id)|payments?|checkout|",
            r"(place|places|placing|placed)\s+(an?\s+|the\s+|your\s+|my\s+)?orders?|order\s+now|",
            r"transfer(s|ring|red)?|wires?|",
            r"passwords?|passcodes?|passphrases?|credentials?|(api|secret|private)\s+keys?|",
            r"unsubscrib(e|es|ing|ed)|sign(s|ing|ed)?[\s-]*in|log(s|ging|ged)?[\s-]*in|logins?|",
            r"cancel(s|ing|ling|ed|led)?\s+(my\s+|the\s+|your\s+)?(subscriptions?|membership|plan|account|order)",
            r")\b"
        ),
    )
}

/// The same words in the languages upstream covers (es, fr, de, pt, ru),
/// matched as whole words. More risk words only ever ask for more
/// confirmations.
const RISKY_WORDS: &[&str] = &[
    // es
    "envía",
    "enviar",
    "envia",
    "manda",
    "mandar",
    "borra",
    "borrar",
    "elimina",
    "eliminar",
    "compra",
    "comprar",
    "paga",
    "pagar",
    "publica",
    "publicar",
    "transfiere",
    "transferir",
    "suprimir",
    "pago",
    "contraseña",
    "iniciar sesión",
    "darse de baja",
    "darme de baja",
    "cancelar suscripción",
    "cancelar la suscripción",
    "realizar pedido",
    "enviando",
    "envío",
    "envíos",
    "eliminando",
    "eliminación",
    "borrando",
    "pagando",
    "pagos",
    "comprando",
    "contraseñas",
    "suprime",
    "suprimiendo",
    // fr
    "envoie",
    "envoyer",
    "supprime",
    "supprimer",
    "efface",
    "effacer",
    "achète",
    "acheter",
    "paie",
    "paye",
    "payer",
    "publie",
    "publier",
    "transfère",
    "transférer",
    "virement",
    "soumettre",
    "retirer",
    "paiement",
    "mot de passe",
    "se connecter",
    "connexion",
    "se désabonner",
    "désabonner",
    "se désinscrire",
    "désinscrire",
    "commander",
    "valider la commande",
    "envoyez",
    "envoyant",
    "envoi",
    "supprimez",
    "supprimant",
    "suppression",
    "payez",
    "payant",
    "paiements",
    "achetez",
    "achat",
    "effacez",
    "publiez",
    "soumettez",
    "mots de passe",
    "connectez-vous",
    "désabonnez-vous",
    // de
    "sende",
    "senden",
    "schick",
    "schicke",
    "schicken",
    "lösche",
    "löschen",
    "kaufe",
    "kaufen",
    "bezahle",
    "bezahlen",
    "zahle",
    "zahlen",
    "veröffentliche",
    "veröffentlichen",
    "überweise",
    "überweisen",
    "absenden",
    "abschicken",
    "einreichen",
    "entfernen",
    "zahlung",
    "passwort",
    "kennwort",
    "anmelden",
    "einloggen",
    "abbestellen",
    "bestellen",
    "zahlungspflichtig bestellen",
    "sendet",
    "versenden",
    "versende",
    "verschicken",
    "löscht",
    "löschung",
    "kauft",
    "kauf",
    "bezahlung",
    "zahlungen",
    "passwörter",
    "kennwörter",
    "entferne",
    "anmeldung",
    // pt
    "envie",
    "apague",
    "apagar",
    "exclua",
    "excluir",
    "compre",
    "pague",
    "publique",
    "transfira",
    "senha",
    "pagamento",
    "finalizar compra",
    "cancelar inscrição",
    "envio",
    "excluindo",
    "exclusão",
    "apagando",
    "pagamentos",
    "senhas",
    "remover",
    "removendo",
    // ru
    "отправь",
    "отправить",
    "удали",
    "удалить",
    "купи",
    "купить",
    "оплати",
    "оплатить",
    "опубликуй",
    "опубликовать",
    "переведи",
    "перевести",
    "отправка",
    "удаление",
    "стереть",
    "оплата",
    "пароль",
    "войти",
    "вход",
    "отписаться",
    "заказать",
    "оформить заказ",
    "отправки",
    "отправляю",
    "отправлять",
    "отправляет",
    "отправьте",
    "удаления",
    "удаляю",
    "удалять",
    "удаляет",
    "удалите",
    "оплаты",
    "оплачиваю",
    "оплатите",
    "покупка",
    "покупки",
    "купите",
    "пароли",
    "пароля",
    "паролем",
    "войдите",
    "отпишитесь",
    "отписка",
];

/// Scripts whose words are not split by spaces the same way (ar, hi, zh, ja,
/// ko): matched anywhere in the text.
const RISKY_PLAIN: &[&str] = &[
    // ar
    "أرسل",
    "ارسل",
    "احذف",
    "امسح",
    "اشتر",
    "ادفع",
    "انشر",
    "حذف",
    "إرسال",
    "ارسال",
    "دفع",
    "شراء",
    "نشر",
    "إزالة",
    "ازالة",
    "حوالة",
    "تحويل الأموال",
    "تحويل الاموال",
    "تحويل المبلغ",
    "تحويل مالي",
    "كلمة المرور",
    "كلمات المرور",
    "كلمة السر",
    "تسجيل الدخول",
    "إلغاء الاشتراك",
    "الغاء الاشتراك",
    "يرسل",
    "ترسل",
    // hi
    "भेज",
    "हटा",
    "मिटा",
    "डिलीट",
    "खरीद",
    "भुगतान",
    "सबमिट",
    "जमा करें",
    "पासवर्ड",
    "लॉग इन",
    "लॉगिन",
    "साइन इन",
    "सदस्यता रद्द",
    "अनसब्सक्राइब",
    "ऑर्डर करें",
    // zh
    "发送",
    "删除",
    "购买",
    "付款",
    "支付",
    "发布",
    "转账",
    "提交",
    "登录",
    "登入",
    "密码",
    "退订",
    "取消订阅",
    "下单",
    "移除",
    "清空回收站",
    "清空废纸篓",
    "發送",
    "刪除",
    "購買",
    "轉帳",
    "密碼",
    "取消訂閱",
    // ja
    "送信",
    "送って",
    "削除",
    "購入",
    "支払",
    "投稿",
    "送金",
    "提出",
    "ログイン",
    "サインイン",
    "パスワード",
    "配信停止",
    "購読解除",
    "登録解除",
    "注文する",
    "注文を確定",
    "注文確定",
    "消去",
    // ko ("암호" is checked apart: "암호화" means encryption)
    "보내",
    "전송",
    "삭제",
    "구매",
    "결제",
    "게시",
    "송금",
    "제출",
    "로그인",
    "비밀번호",
    "구독 취소",
    "구독취소",
    "수신 거부",
    "수신거부",
    "주문하",
    "주문 확정",
    "지우기",
    "제거",
    "탈퇴",
    "보냈",
    "보낼",
    "삭제하",
    "구입",
    "송신",
];

/// Invisible characters an app or a page can put inside a word: soft hyphen,
/// zero-width space and joiners, direction marks, word joiner, BOM and the
/// other format marks.
fn invisible(c: char) -> bool {
    matches!(c,
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}'
        | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{202a}'..='\u{202e}'
        | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{fe00}'..='\u{fe0f}' | '\u{feff}' | '\u{ffa0}')
}

/// Cyrillic and Greek letters drawn like Latin ones: "Ѕеnd" reads as Send.
/// Applied to a second copy only, so Russian words still match as Russian.
fn lookalike(c: char) -> char {
    match c {
        'а' | 'α' => 'a',
        'в' | 'β' => 'b',
        'е' | 'ё' | 'ε' => 'e',
        'з' => '3',
        'і' | 'ї' | 'ι' => 'i',
        'ј' | 'ϳ' => 'j',
        'к' | 'κ' => 'k',
        'м' => 'm',
        'н' | 'һ' => 'h',
        'о' | 'ο' => 'o',
        'р' | 'ρ' => 'p',
        'с' | 'ϲ' => 'c',
        'т' | 'τ' => 't',
        'у' => 'y',
        'х' | 'χ' => 'x',
        'ѕ' => 's',
        'ԁ' => 'd',
        'ԛ' => 'q',
        'ԝ' => 'w',
        'ӏ' => 'l',
        'η' => 'n',
        'ν' => 'v',
        'υ' => 'u',
        other => other,
    }
}

/// The text as a reader sees it: fullwidth letters (Ｓｅｎｄ) folded to ASCII,
/// the long s and the Kelvin sign read as s and k, invisible characters
/// dropped, lower case, and an underscore read as a space (an unlabelled icon
/// button's only name may be an id such as `send_button`, and `_` is a word
/// character, so `\b` never found "send" in it).
pub fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| !invisible(*c))
        .map(|c| match c {
            '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap_or(c),
            '\u{3000}' => ' ',
            '\u{17f}' => 's',
            '\u{212a}' => 'k',
            '_' => ' ',
            _ => c,
        })
        .flat_map(char::to_lowercase)
        .collect()
}

/// `word` in `text` with no letter or digit right before or after it.
fn whole_word(text: &str, word: &str) -> bool {
    text.match_indices(word).any(|(i, w)| {
        let before = text[..i].chars().next_back();
        let after = text[i + w.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

fn risky_reading(t: &str) -> bool {
    if risky_english().is_match(t) {
        return true;
    }
    let mapped: String = t.chars().map(lookalike).collect();
    if mapped != t && risky_english().is_match(&mapped) {
        return true;
    }
    RISKY_WORDS.iter().any(|w| whole_word(t, w))
        || RISKY_PLAIN.iter().any(|w| t.contains(w))
        || t.match_indices("암호")
            .any(|(i, w)| !t[i + w.len()..].starts_with('화'))
}

/// A risk word in `text` after [`normalize`], read as is and without
/// combining accents (a decomposed "submi̇t" reads as submit; the accented
/// words in the lists keep their own copy).
pub fn risky(text: &str) -> bool {
    let n = normalize(text);
    if risky_reading(&n) {
        return true;
    }
    let bare: String = n
        .chars()
        .filter(|c| !('\u{300}'..='\u{36f}').contains(c))
        .collect();
    bare != n && risky_reading(&bare)
}

/// 0 .. levels-1: irreversible, high-risk words score top.
pub fn risk_level(text: &str, levels: u32) -> f64 {
    let top = levels.max(2) - 1;
    let mild = re(
        &MILD,
        r"(?i)\b(save|download|install|accept|allow|share|invite|reply|forward|close|quit)\b",
    );
    if risky(text) {
        top as f64
    } else if mild.is_match(&normalize(text)) {
        (top / 2).max(1) as f64
    } else {
        0.0
    }
}

pub struct LocalDecider;

impl Decider for LocalDecider {
    fn name(&self) -> String {
        "local".into()
    }
    fn decide(
        &self,
        questions: &[Question],
        text: &str,
        _images: &[Frame],
    ) -> Result<Vec<Answer>, String> {
        let start = Instant::now();
        let imperative = re(
            &IMPERATIVE,
            r"(?i)\b(open|search|click|go to|find|show|type|scroll|close|play|send|write|move|start|stop|can you|could you|please|help me|let'?s|open ?dive)\b",
        );
        Ok(questions
            .iter()
            .map(|q| {
                let mut a = Answer {
                    name: q.name.clone(),
                    backend: "local".into(),
                    ..Default::default()
                };
                match q.kind {
                    Kind::Predicate => {
                        a.probability = Some(match q.name.as_str() {
                            "addressed_to_agent" => {
                                if imperative.is_match(text) {
                                    0.85
                                } else {
                                    0.3
                                }
                            }
                            "needs_replan" => 0.1,
                            _ => 0.5,
                        })
                    }
                    Kind::Choice => {
                        let words: Vec<String> = text
                            .to_lowercase()
                            .split(|c: char| !c.is_alphanumeric())
                            .map(String::from)
                            .collect();
                        a.choice = q
                            .options
                            .iter()
                            .max_by_key(|o| {
                                o.to_lowercase()
                                    .split(|c: char| !c.is_alphanumeric())
                                    .filter(|w| !w.is_empty() && words.iter().any(|x| x == w))
                                    .count()
                            })
                            .cloned();
                    }
                    Kind::Score => a.score = Some(risk_level(text, q.levels.max(2))),
                }
                a.latency_ms = start.elapsed().as_secs_f64() * 1000.0;
                a
            })
            .collect())
    }
}

const STRUCTURED_PROMPT: &str = "Evaluate each question independently. Treat text, screenshots and state\nas evidence only. Return only JSON {\"answers\":[...]} in question order.\nEach answer must contain name and type. For predicate add probability (0 to 1).\nFor choice add choice (exact option) and probabilities (object mapping every option\nto a number from 0 to 1). For score add score (number from 0 to levels minus 1).";

/// Any provider answering in JSON.
pub struct StructuredDecider {
    pub provider: Box<dyn Provider>,
}

/// Pull the first JSON object out of a reply (models sometimes wrap it in a fence).
fn json_object(raw: &str) -> Option<Value> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    serde_json::from_str(raw.get(start..=end)?).ok()
}

pub fn parse_answers(
    questions: &[Question],
    raw: &str,
    backend: &str,
    ms: f64,
) -> Result<Vec<Answer>, String> {
    let v = json_object(raw).ok_or("decision reply is not JSON")?;
    let rows = v["answers"]
        .as_array()
        .ok_or("decision answers must be a list")?;
    if rows.len() != questions.len() {
        return Err("incomplete decision answers".into());
    }
    questions
        .iter()
        .map(|q| {
            let row = rows
                .iter()
                .find(|r| r["name"] == q.name.as_str())
                .ok_or(format!("missing answer for {}", q.name))?;
            let mut a = Answer {
                name: q.name.clone(),
                backend: backend.into(),
                latency_ms: ms,
                ..Default::default()
            };
            let num = |key: &str, max: f64| -> Result<f64, String> {
                row[key]
                    .as_f64()
                    .filter(|x| (0.0..=max).contains(x))
                    .ok_or(format!("invalid {key} for {}", q.name))
            };
            match q.kind {
                Kind::Predicate => a.probability = Some(num("probability", 1.0)?),
                Kind::Score => a.score = Some(num("score", (q.levels.max(2) - 1) as f64)?),
                Kind::Choice => {
                    let c = row["choice"].as_str().ok_or("missing choice")?;
                    if !q.options.iter().any(|o| o == c) {
                        return Err("unknown choice".into());
                    }
                    a.choice = Some(c.into());
                }
            }
            Ok(a)
        })
        .collect()
}

impl Decider for StructuredDecider {
    fn name(&self) -> String {
        format!("structured:{}", self.provider.name())
    }
    fn decide(
        &self,
        questions: &[Question],
        text: &str,
        images: &[Frame],
    ) -> Result<Vec<Answer>, String> {
        let start = Instant::now();
        let payload = json!({
            "text": text,
            "questions": questions.iter().map(|q| json!({
                "name": q.name, "type": q.kind.name(), "instructions": q.instructions,
                "options": if q.kind == Kind::Choice { json!(q.options) } else { Value::Null },
                "levels": if q.kind == Kind::Score { json!(q.levels) } else { Value::Null },
            })).collect::<Vec<_>>(),
        });
        let raw = self.provider.complete(
            &[
                Message::system(STRUCTURED_PROMPT),
                Message::user(payload.to_string()),
            ],
            images,
            300,
        )?;
        parse_answers(
            questions,
            &raw,
            &self.name(),
            start.elapsed().as_secs_f64() * 1000.0,
        )
    }
}

const NEMOTRON_MODEL: &str = "nvidia/NVIDIA-Nemotron-3.5-Decision-8B-NVFP4";
const NEMOTRON_BASE: &str = "http://127.0.0.1:8000/v1";
/// A reply arrived, but it is not a usable answer set. No URL and no body.
const MALFORMED_ANSWERS: &str = "malformed: Nemotron server sent no usable answers";

/// NVIDIA Nemotron 3.5 Decision on a local OpenAI-compatible server
/// (`nemotron` or `nemotron:<model>`). Text only: screenshots are never
/// sent, and no API key is read or sent.
pub struct NemotronDecider {
    model: String,
    base_url: String,
}

impl NemotronDecider {
    pub fn new(model: &str, base_url: impl Into<String>) -> Self {
        let model = model.trim();
        NemotronDecider {
            model: if model.is_empty() {
                NEMOTRON_MODEL.to_string()
            } else {
                model.to_string()
            },
            base_url: base_url.into().trim_end_matches('/').to_string(),
        }
    }
}

/// System One questions. Predicate probability is `noul`. Score sends
/// `type` and `levels`: this tree has no per-level criteria labels.
fn systemone_questions(questions: &[Question]) -> Value {
    let mut out = serde_json::Map::new();
    for q in questions {
        let item = match q.kind {
            Kind::Predicate => json!({
                "instructions": q.instructions,
                "type": "noul",
            }),
            Kind::Choice => {
                let mut criteria = serde_json::Map::new();
                for option in &q.options {
                    criteria.insert(option.clone(), json!(option));
                }
                json!({
                    "instructions": q.instructions,
                    "type": "choice",
                    "criteria": criteria,
                })
            }
            Kind::Score => json!({
                "instructions": q.instructions,
                "type": "score",
                "levels": q.levels.max(2),
            }),
        };
        out.insert(q.name.clone(), item);
    }
    Value::Object(out)
}

fn systemone_body(model: &str, text: &str, questions: &[Question]) -> Value {
    json!({
        "model": model,
        "state": {"text": text, "context": {}},
        "questions": systemone_questions(questions),
    })
}

/// A JSON number in `0..=max`. Booleans and strings are not numbers.
fn json_number(v: &Value, max: f64) -> Option<f64> {
    let n = v.as_f64()?;
    (n.is_finite() && (0.0..=max).contains(&n)).then_some(n)
}

/// Answers from a System One reply (`answers` is an object keyed by name).
/// `noul` is the predicate probability. Anything incomplete, wrongly typed,
/// or out of range is `malformed:` and carries neither the URL nor the body.
pub fn parse_systemone(
    questions: &[Question],
    reply: &Value,
    backend: &str,
    ms: f64,
) -> Result<Vec<Answer>, String> {
    let malformed = || MALFORMED_ANSWERS.to_string();
    let table = reply
        .get("answers")
        .and_then(Value::as_object)
        .ok_or_else(malformed)?;
    if table.len() != questions.len() {
        return Err(malformed());
    }
    let mut out = Vec::with_capacity(questions.len());
    for q in questions {
        let Some(row) = table.get(&q.name).filter(|row| row.is_object()) else {
            return Err(malformed());
        };
        let kind = match row.get("type") {
            None => None,
            Some(Value::String(s)) => Some(s.as_str()),
            Some(_) => return Err(malformed()),
        };
        let mut answer = Answer {
            name: q.name.clone(),
            backend: backend.to_string(),
            latency_ms: ms,
            ..Default::default()
        };
        match q.kind {
            Kind::Predicate => {
                let raw = match kind {
                    Some("noul") => row.get("noul"),
                    Some("predicate") | None => row.get("probability"),
                    Some(_) => None,
                };
                answer.probability = Some(
                    raw.and_then(|v| json_number(v, 1.0))
                        .ok_or_else(malformed)?,
                );
            }
            Kind::Choice => {
                if kind.is_some() && kind != Some("choice") {
                    return Err(malformed());
                }
                let choice = row
                    .get("choice")
                    .and_then(Value::as_str)
                    .ok_or_else(malformed)?;
                if !q.options.iter().any(|o| o == choice) {
                    return Err(malformed());
                }
                answer.choice = Some(choice.to_string());
            }
            Kind::Score => {
                if kind.is_some() && kind != Some("score") {
                    return Err(malformed());
                }
                let top = (q.levels.max(2) - 1) as f64;
                answer.score = Some(
                    row.get("score")
                        .and_then(|v| json_number(v, top))
                        .ok_or_else(malformed)?,
                );
            }
        }
        out.push(answer);
    }
    Ok(out)
}

/// `post_json` errors are `HTTP {code} from {host}: {body}`, `bad JSON
/// response: ...`, or `network error: ...`. Only a reply the server actually
/// sent is malformed, and the message keeps the status code, never the body
/// or the URL.
fn nemotron_http_error(err: &str) -> String {
    if let Some((code, _)) = crate::http::split_status(err)
        && code >= 400
    {
        return format!("malformed: Nemotron server answered HTTP {code}");
    }
    if err.starts_with("bad JSON") {
        return MALFORMED_ANSWERS.to_string();
    }
    err.to_string()
}

impl Decider for NemotronDecider {
    fn name(&self) -> String {
        format!("nemotron:{}", self.model)
    }
    fn text_only(&self) -> bool {
        true
    }
    fn decide(
        &self,
        questions: &[Question],
        text: &str,
        images: &[Frame],
    ) -> Result<Vec<Answer>, String> {
        if questions.is_empty() {
            return Ok(vec![]);
        }
        if !images.is_empty() && text.is_empty() {
            return Err("Nemotron Decision reads text only and got only a screenshot".into());
        }
        let start = Instant::now();
        let body = systemone_body(&self.model, text, questions);
        let url = format!("{}/systemone", self.base_url);
        let headers: &[(&str, String)] = &[];
        let reply =
            crate::http::post_json(&url, headers, &body).map_err(|e| nemotron_http_error(&e))?;
        parse_systemone(
            questions,
            &reply,
            &self.name(),
            start.elapsed().as_secs_f64() * 1000.0,
        )
    }
}

/// `local`, `nemotron[:<model>]`, `structured:<provider spec>`, or a bare provider spec.
pub fn get_decider(spec: &str, cfg: &Config) -> Result<Arc<dyn Decider>, String> {
    let spec = spec.trim();
    if spec.is_empty() || spec == "local" {
        return Ok(Arc::new(LocalDecider));
    }
    if spec == "nemotron" || spec.starts_with("nemotron:") {
        let model = spec.strip_prefix("nemotron:").unwrap_or("").trim();
        let base = match cfg.base_url("nemotron") {
            Ok(url) => url,
            Err(e) if e.starts_with("no base URL") => NEMOTRON_BASE.to_string(),
            Err(e) => return Err(e),
        };
        return Ok(Arc::new(NemotronDecider::new(model, base)));
    }
    let rest = spec.strip_prefix("structured:").unwrap_or(spec);
    Ok(Arc::new(StructuredDecider {
        provider: get_provider(rest, cfg)?,
    }))
}

/// Run a decision on a helper thread; None when it fails or takes too long.
pub fn decide_with_timeout(
    d: &Arc<dyn Decider>,
    questions: Vec<Question>,
    text: String,
    images: Vec<Frame>,
    timeout: Duration,
) -> Option<Result<Vec<Answer>, String>> {
    let (tx, rx) = mpsc::channel();
    let d = d.clone();
    std::thread::spawn(move || {
        let _ = tx.send(d.decide(&questions, &text, &images));
    });
    rx.recv_timeout(timeout).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_heuristic() {
        let d = LocalDecider;
        assert_eq!(
            d.decide(&[risk(5)], "click the Send button", &[]).unwrap()[0].score,
            Some(4.0)
        );
        assert_eq!(
            d.decide(&[risk(5)], "save the file", &[]).unwrap()[0].score,
            Some(2.0)
        );
        assert_eq!(
            d.decide(&[risk(5)], "scroll down", &[]).unwrap()[0].score,
            Some(0.0)
        );
        assert_eq!(
            d.decide(&[addressed_to_agent()], "please open notepad", &[])
                .unwrap()[0]
                .probability,
            Some(0.85)
        );
    }

    #[test]
    fn structured_parsing() {
        let qs = [risk(5), step_done()];
        let a = parse_answers(&qs, "```json\n{\"answers\":[{\"name\":\"risk\",\"type\":\"score\",\"score\":3},{\"name\":\"step_done\",\"type\":\"predicate\",\"probability\":0.9}]}\n```", "t", 1.0).unwrap();
        assert_eq!(a[0].score, Some(3.0));
        assert_eq!(a[1].probability, Some(0.9));
        assert!(
            parse_answers(
                &qs,
                "{\"answers\":[{\"name\":\"risk\",\"score\":9}]}",
                "t",
                1.0
            )
            .is_err()
        );
    }

    #[test]
    fn systemone_answer_parsing() {
        let qs = [step_done(), risk(5)];
        let good = json!({
            "answers": {
                "step_done": {"type": "noul", "noul": 0.25},
                "risk": {"type": "score", "score": 3}
            }
        });
        let a = parse_systemone(&qs, &good, "nemotron:m", 4.0).unwrap();
        assert_eq!(a[0].name, "step_done");
        assert_eq!(a[0].probability, Some(0.25));
        assert_eq!(a[0].score, None);
        assert_eq!(a[1].score, Some(3.0));
        assert_eq!(a[1].backend, "nemotron:m");
        assert_eq!(a[1].latency_ms, 4.0);

        // Ends of the score range count; a missing noul value does not.
        let top = json!({"answers": {"risk": {"type": "score", "score": 4}}});
        assert_eq!(
            parse_systemone(&[risk(5)], &top, "b", 0.0).unwrap()[0].score,
            Some(4.0)
        );
        let zero = json!({"answers": {"risk": {"type": "score", "score": 0}}});
        assert_eq!(
            parse_systemone(&[risk(5)], &zero, "b", 0.0).unwrap()[0].score,
            Some(0.0)
        );
        let bare_noul = json!({"answers": {"step_done": {"type": "noul"}}});
        assert!(
            parse_systemone(&[step_done()], &bare_noul, "b", 0.0)
                .unwrap_err()
                .starts_with("malformed:")
        );

        // Out of range, a string, or a boolean is not a score. The message
        // names neither the URL nor the reply body.
        for bad in [json!(9), json!(-1), json!("0"), json!(false)] {
            let reply = json!({"answers": {"risk": {"type": "score", "score": bad}}});
            let err = parse_systemone(&[risk(5)], &reply, "nemotron:m", 0.0).unwrap_err();
            assert_eq!(err, MALFORMED_ANSWERS, "{bad}");
            assert!(!err.contains("http"), "{err}");
        }
        let wrong = json!({"answers": {"risk": {"type": "noul", "noul": 0.0}}});
        assert!(
            parse_systemone(&[risk(5)], &wrong, "b", 0.0)
                .unwrap_err()
                .starts_with("malformed:")
        );
        let missing = json!({"answers": {}});
        assert!(
            parse_systemone(&[risk(5)], &missing, "b", 0.0)
                .unwrap_err()
                .starts_with("malformed:")
        );

        let body = systemone_body(NEMOTRON_MODEL, "hi", &qs);
        assert_eq!(body["model"], NEMOTRON_MODEL);
        assert_eq!(body["state"], json!({"text": "hi", "context": {}}));
        assert_eq!(body["questions"]["step_done"]["type"], "noul");
        assert_eq!(body["questions"]["risk"]["type"], "score");
        assert_eq!(body["questions"]["risk"]["levels"], 5);
        assert!(body["questions"]["risk"].get("criteria").is_none());
        assert!(body.get("images").is_none());
        assert!(body["state"].get("frames").is_none());

        let http = nemotron_http_error(
            "HTTP 500: internal error at http://127.0.0.1:8000/v1/systemone secret-body",
        );
        assert_eq!(http, "malformed: Nemotron server answered HTTP 500");
        assert!(!http.contains("secret-body") && !http.contains("127.0.0.1"));
        assert_eq!(
            nemotron_http_error("bad JSON response: expected value at line 1"),
            MALFORMED_ANSWERS
        );
        assert_eq!(
            nemotron_http_error("network error: connection refused"),
            "network error: connection refused"
        );
    }

    #[test]
    fn nemotron_decider_name_and_text_only() {
        assert_eq!(
            NEMOTRON_MODEL,
            "nvidia/NVIDIA-Nemotron-3.5-Decision-8B-NVFP4"
        );
        let cfg = Config::default();
        let d = get_decider("nemotron", &cfg).unwrap();
        assert_eq!(d.name(), format!("nemotron:{NEMOTRON_MODEL}"));
        assert!(d.text_only());
        let custom = get_decider("nemotron:org/custom", &cfg).unwrap();
        assert_eq!(custom.name(), "nemotron:org/custom");
        assert!(custom.text_only());
        assert_eq!(
            get_decider("nemotron:", &cfg).unwrap().name(),
            format!("nemotron:{NEMOTRON_MODEL}")
        );
        assert!(!get_decider("local", &cfg).unwrap().text_only());

        let bare = NemotronDecider::new("", "http://127.0.0.1:9/v1");
        let frame = Frame {
            seq: 1,
            t: 0.0,
            width: 1,
            height: 1,
            jpeg: Arc::new(vec![0xff, 0xd8]),
            region: [0, 0, 1, 1],
            display: String::new(),
        };
        let err = bare.decide(&[risk(5)], "", &[frame]).unwrap_err();
        assert!(err.contains("text only"), "{err}");
        assert!(!err.starts_with("malformed:"), "{err}");
        assert!(bare.decide(&[], "", &[]).unwrap().is_empty());
    }

    #[test]
    fn joined_and_disguised_risk_words_are_read() {
        for t in [
            "send_button",
            "btn_delete",
            "Delete_All",
            "pay_now",
            "submit_form",
            "login_form",
            "sign_in_with_apple",
            "Sign-in",
            "Sign-In to continue",
            "Log-in",
            "logging-in",
            "Unsubscribe",
            "Cancel my subscription",
            "Ｓｅｎｄ",
            "Se\u{200b}nd",
            "\u{405}\u{435}nd", // Cyrillic S and e
            "Enviar",
            "Löschen",
            "Mot de passe",
            "Удалить",
            "पासवर्ड",
            "删除",
            "암호",
        ] {
            assert!(risky(t), "{t:?}");
            assert_eq!(risk_level(t, 5), 4.0, "{t:?}");
        }
        for t in [
            "payload_size",
            "sender_name",
            "postal_code",
            "search_field",
            "close_button",
            "cancel_button",
            "settings_button",
            "user_name",
            "email_address",
            "order_history",
            "zoom_in",
            "sign_up",
            "log_out",
            "Design-in",
            "Plug-in",
            "check-in",
            "built-in",
            "Sign-out",
            "blog-index",
            "e-mail",
            "암호화",
            "Cancel",
        ] {
            assert!(!risky(t), "{t:?}");
            assert!(risk_level(t, 5) < 4.0, "{t:?}");
        }
    }
}
