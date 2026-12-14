//! `AskUserQuestion` as a picker of its own, not a permission: one tab per question, the
//! options with their descriptions, a free-text "Other", and an answer Claude can read.
//!
//! Claude Code reads the answers from the `updatedInput` of the permission reply:
//! `{"questions": [...], "answers": {"<question text>": "<label>"}}`, multi-select labels
//! joined with ", " (the SDK's `AskUserQuestionOutput`).

use serde_json::{Map, Value, json};

/// The label Claude puts on the option it recommends.
const RECOMMENDED: &str = "(Recommended)";

#[derive(Debug, Clone, PartialEq)]
pub struct Opt {
    pub label: String,
    pub description: String,
}

impl Opt {
    /// The label without " (Recommended)".
    pub fn short(&self) -> &str {
        self.label.trim_end_matches(RECOMMENDED).trim_end()
    }

    pub fn recommended(&self) -> bool {
        self.label.trim_end().ends_with(RECOMMENDED)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Question {
    pub question: String,
    pub header: String,
    pub multi: bool,
    pub options: Vec<Opt>,
}

/// Where the picker is and what has been chosen.
#[derive(Debug, Clone, PartialEq)]
pub struct Ask {
    pub questions: Vec<Question>,
    /// The tab shown: a question, or `questions.len()` for "Submit" (only with several).
    pub tab: usize,
    /// Per question: the row the cursor is on (`options.len()` is "Other").
    pub cursor: Vec<usize>,
    /// Per question: the options picked, in order.
    pub picked: Vec<Vec<usize>>,
    /// Per question: the text typed for "Other".
    pub other: Vec<String>,
    /// Typing into the current question's "Other".
    pub typing: bool,
}

/// What a key or a click did to the picker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Stay,
    Submit,
    Dismiss,
}

impl Ask {
    /// The picker for an `AskUserQuestion` input; `None` when it does not have that shape.
    pub fn parse(input: &Value) -> Option<Self> {
        let qs = input.get("questions")?.as_array()?;
        let mut questions = Vec::new();
        for q in qs {
            let s = |k: &str| {
                q.get(k)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let options: Vec<Opt> = q
                .get("options")
                .and_then(Value::as_array)
                .map(|os| {
                    os.iter()
                        .map(|o| Opt {
                            label: o
                                .get("label")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            description: o
                                .get("description")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        })
                        .collect()
                })
                .unwrap_or_default();
            questions.push(Question {
                question: s("question"),
                header: s("header"),
                multi: q
                    .get("multiSelect")
                    .and_then(Value::as_bool)
                    .unwrap_or(false),
                options,
            });
        }
        if questions.is_empty() || questions.iter().any(|q| q.question.is_empty()) {
            return None;
        }
        let n = questions.len();
        // The cursor starts on the recommended option.
        let cursor = questions
            .iter()
            .map(|q| q.options.iter().position(Opt::recommended).unwrap_or(0))
            .collect();
        Some(Self {
            questions,
            tab: 0,
            cursor,
            picked: vec![Vec::new(); n],
            other: vec![String::new(); n],
            typing: false,
        })
    }

    /// Several questions get a last "Submit" tab.
    pub fn tabs(&self) -> usize {
        if self.questions.len() > 1 {
            self.questions.len() + 1
        } else {
            1
        }
    }

    pub fn on_submit(&self) -> bool {
        self.tab >= self.questions.len()
    }

    /// Rows of the current question: its options and "Other".
    pub fn rows(&self) -> usize {
        self.questions
            .get(self.tab)
            .map_or(0, |q| q.options.len() + 1)
    }

    pub fn answered(&self, q: usize) -> bool {
        !self.picked[q].is_empty() || !self.other[q].trim().is_empty()
    }

    pub fn all_answered(&self) -> bool {
        (0..self.questions.len()).all(|q| self.answered(q))
    }

    pub fn next_tab(&mut self) {
        self.typing = false;
        self.tab = (self.tab + 1) % self.tabs();
    }

    pub fn prev_tab(&mut self) {
        self.typing = false;
        self.tab = (self.tab + self.tabs() - 1) % self.tabs();
    }

    pub fn up(&mut self) {
        if let Some(c) = self.cursor.get_mut(self.tab) {
            let n = self.questions[self.tab].options.len() + 1;
            *c = (*c + n - 1) % n;
            self.typing = false;
        }
    }

    pub fn down(&mut self) {
        if let Some(c) = self.cursor.get_mut(self.tab) {
            let n = self.questions[self.tab].options.len() + 1;
            *c = (*c + 1) % n;
            self.typing = false;
        }
    }

    /// Choose row `row` of the current question: a single choice moves on (or submits the
    /// last), a multi choice toggles, "Other" starts typing.
    pub fn choose(&mut self, row: usize) -> Outcome {
        if self.on_submit() {
            return if self.all_answered() {
                Outcome::Submit
            } else {
                self.tab = (0..self.questions.len())
                    .find(|&q| !self.answered(q))
                    .unwrap_or(0);
                Outcome::Stay
            };
        }
        let q = self.tab;
        let n = self.questions[q].options.len();
        if row > n {
            return Outcome::Stay;
        }
        self.cursor[q] = row;
        if row == n {
            self.typing = true;
            return Outcome::Stay;
        }
        if self.questions[q].multi {
            if let Some(at) = self.picked[q].iter().position(|&p| p == row) {
                self.picked[q].remove(at);
            } else {
                self.picked[q].push(row);
            }
            return Outcome::Stay;
        }
        self.picked[q] = vec![row];
        self.other[q].clear();
        self.advance()
    }

    /// After an answer: the next unanswered question, or submit when there is none and there
    /// is only one question.
    fn advance(&mut self) -> Outcome {
        self.typing = false;
        if self.questions.len() == 1 {
            return Outcome::Submit;
        }
        self.tab = (self.tab + 1..self.questions.len())
            .find(|&q| !self.answered(q))
            .unwrap_or(self.questions.len());
        Outcome::Stay
    }

    /// Enter: on a multi question, move on once something is picked; else choose the row.
    pub fn enter(&mut self) -> Outcome {
        if self.typing {
            let q = self.tab;
            if self.other[q].trim().is_empty() {
                self.typing = false;
                return Outcome::Stay;
            }
            if !self.questions[q].multi {
                self.picked[q].clear();
            }
            return self.advance();
        }
        if !self.on_submit() && self.questions[self.tab].multi && self.answered(self.tab) {
            let row = self.cursor[self.tab];
            if row == self.questions[self.tab].options.len() {
                self.typing = true;
                return Outcome::Stay;
            }
            return self.advance();
        }
        let row = self.cursor.get(self.tab).copied().unwrap_or(0);
        self.choose(row)
    }

    pub fn type_char(&mut self, c: char) {
        let q = self.tab;
        if let Some(t) = self.other.get_mut(q) {
            t.push(c);
            // One answer to a single-choice question: typing your own replaces the pick.
            if !self.questions[q].multi {
                self.picked[q].clear();
            }
        }
    }

    pub fn backspace(&mut self) {
        if let Some(t) = self.other.get_mut(self.tab) {
            t.pop();
        }
    }

    /// The answer for question `q`: labels (multi joined with ", "), then the "Other" text.
    /// A single-choice question has one or the other, never both.
    pub fn answer(&self, q: usize) -> String {
        let mut parts: Vec<String> = self.picked[q]
            .iter()
            .map(|&i| self.questions[q].options[i].label.clone())
            .collect();
        let other = self.other[q].trim();
        if !other.is_empty() {
            parts.push(other.to_owned());
        }
        parts.join(", ")
    }

    /// The `updatedInput` for Claude Code: the questions as asked, and the answers.
    pub fn updated_input(&self, input: &Value) -> Value {
        let mut answers = Map::new();
        for (i, q) in self.questions.iter().enumerate() {
            answers.insert(q.question.clone(), Value::String(self.answer(i)));
        }
        json!({
            "questions": input.get("questions").cloned().unwrap_or(Value::Null),
            "answers": answers,
        })
    }

    /// [`Ask::answer`] as shown: labels without "(Recommended)".
    pub fn shown_answer(&self, q: usize) -> String {
        let mut parts: Vec<String> = self.picked[q]
            .iter()
            .map(|&i| self.questions[q].options[i].short().to_owned())
            .collect();
        let other = self.other[q].trim();
        if !other.is_empty() {
            parts.push(other.to_owned());
        }
        parts.join(", ")
    }

    /// One line for the transcript: what was answered.
    pub fn summary(&self) -> String {
        (0..self.questions.len())
            .map(|i| {
                let h = &self.questions[i].header;
                let a = self.shown_answer(i);
                if h.is_empty() { a } else { format!("{h}: {a}") }
            })
            .collect::<Vec<_>>()
            .join(" · ")
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    fn two() -> Value {
        json!({"questions": [
            {"question": "Which first?", "header": "Next", "multiSelect": false, "options": [
                {"label": "Fix the clock", "description": "small"},
                {"label": "Tap (Recommended)", "description": "medium"}]},
            {"question": "Which sides?", "header": "Sides", "multiSelect": true, "options": [
                {"label": "Left", "description": ""},
                {"label": "Right", "description": ""}]}]})
    }

    #[test]
    fn the_cursor_starts_on_the_recommended_option() {
        let a = Ask::parse(&two()).unwrap();
        assert_eq!(a.cursor, vec![1, 0]);
        assert_eq!(a.questions[0].options[1].short(), "Tap");
    }

    #[test]
    fn a_single_question_submits_on_its_choice() {
        let input = json!({"questions": [two()["questions"][0].clone()]});
        let mut a = Ask::parse(&input).unwrap();
        assert_eq!(a.tabs(), 1);
        assert_eq!(a.choose(0), Outcome::Submit);
        assert_eq!(
            a.updated_input(&input)["answers"],
            json!({"Which first?": "Fix the clock"})
        );
    }

    #[test]
    fn several_questions_walk_to_submit_and_multi_joins_labels() {
        let input = two();
        let mut a = Ask::parse(&input).unwrap();
        assert_eq!(a.enter(), Outcome::Stay);
        assert_eq!(a.tab, 1);
        a.choose(0);
        a.choose(1);
        assert_eq!(a.enter(), Outcome::Stay);
        assert!(a.on_submit());
        assert_eq!(a.enter(), Outcome::Submit);
        let v = a.updated_input(&input);
        assert_eq!(v["answers"]["Which first?"], "Tap (Recommended)");
        assert_eq!(v["answers"]["Which sides?"], "Left, Right");
        assert_eq!(v["questions"], input["questions"]);
    }

    #[test]
    fn submit_with_a_question_left_goes_back_to_it() {
        let mut a = Ask::parse(&two()).unwrap();
        a.tab = 2;
        assert_eq!(a.enter(), Outcome::Stay);
        assert_eq!(a.tab, 0);
    }

    #[test]
    fn other_takes_free_text() {
        let input = json!({"questions": [two()["questions"][0].clone()]});
        let mut a = Ask::parse(&input).unwrap();
        assert_eq!(a.choose(2), Outcome::Stay);
        assert!(a.typing);
        for c in "neither".chars() {
            a.type_char(c);
        }
        assert_eq!(a.enter(), Outcome::Submit);
        assert_eq!(a.answer(0), "neither");
    }

    #[test]
    fn not_a_question_is_none() {
        assert!(Ask::parse(&json!({"command": "ls"})).is_none());
        assert!(Ask::parse(&json!({"questions": []})).is_none());
    }

    #[test]
    fn single_choice_never_sends_a_pick_and_own_text_together() {
        let mut a = Ask::parse(&json!({"questions": [
            {"question": "Which first?", "header": "Next", "multiSelect": false,
             "options": [{"label": "A", "description": ""}, {"label": "B", "description": ""}]},
            {"question": "Which sides?", "header": "Sides", "multiSelect": false,
             "options": [{"label": "Left", "description": ""}]}
        ]}))
        .unwrap();
        assert_eq!(a.choose(1), Outcome::Stay);
        a.prev_tab();
        a.choose(2);
        a.type_char('m');
        a.type_char('e');
        a.next_tab();
        assert_eq!(a.answer(0), "me");
        assert_eq!(a.shown_answer(0), "me");
    }
}
