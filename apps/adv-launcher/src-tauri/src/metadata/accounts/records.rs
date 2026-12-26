use super::{Method, Result, Session, Source};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

#[derive(Copy, Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Status {
    Wish,
    Doing,
    Done,
    OnHold,
    Dropped,
}

const BG: [Status; 5] = [
    Status::Wish,
    Status::Done,
    Status::Doing,
    Status::OnHold,
    Status::Dropped,
];
const VN: [Status; 5] = [
    Status::Doing,
    Status::Done,
    Status::OnHold,
    Status::Dropped,
    Status::Wish,
];

fn code(table: &[Status], status: Status) -> usize {
    table.iter().position(|&s| s == status).unwrap() + 1
}

fn status(table: &[Status], value: &Value) -> Option<Status> {
    table
        .get(usize::try_from(value.as_u64()?.checked_sub(1)?).ok()?)
        .copied()
}

#[derive(Default, Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct Record {
    status: Option<Status>,
    minutes: Option<u64>,
    // Tenths of a point on a ten-point scale.
    score: Option<u64>,
    comment: Option<String>,
    private: Option<bool>,
    recommend: Option<String>,
    spoiler: Option<String>,
    aspects: Value,
    completion: Option<String>,
    notes: Option<String>,
    started: Option<String>,
    finished: Option<String>,
    labels: Vec<u64>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub(crate) enum Change {
    Status {
        status: Status,
        #[serde(default)]
        private: bool,
    },
    Rating {
        score: u64,
        recommend: Option<String>,
        comment: Option<String>,
        spoiler: Option<String>,
    },
    Dates {
        started: Option<String>,
        finished: Option<String>,
    },
    Notes {
        notes: String,
    },
    Minutes,
}

fn string(v: &Value) -> Option<String> {
    v.as_str().map(String::from)
}

fn score(v: &Value) -> Option<u64> {
    v.as_u64().filter(|i| (1..=10).contains(i)).map(|i| i * 10)
}

struct Write {
    method: Method,
    path: String,
    body: Value,
}

// One action is exactly one remote mutation. In particular, never use a
// combined PUT to /work-records, where omitted fields would be cleared.
// The wire format stays in one adapter per service. The host owns consent,
// account and work validation, conflict checks, request pacing and retries.
trait Adapter {
    fn fetch(&self, session: &Session, work: &str) -> Result<Value>;
    fn parse(&self, data: &Value) -> Result<Record>;
    fn plan(
        &self,
        id: &str,
        current: &Record,
        change: Change,
        minutes: Option<u64>,
    ) -> Result<Option<Write>>;
}

struct NextMoe;
struct Bangumi;
struct Vndb;

fn adapter(source: Source) -> &'static dyn Adapter {
    match source {
        Source::Nextmoe => &NextMoe,
        Source::Bangumi => &Bangumi,
        Source::Vndb => &Vndb,
    }
}

impl Adapter for NextMoe {
    fn fetch(&self, session: &Session, work: &str) -> Result<Value> {
        session.call(Method::GET, &format!("/work-records/{work}"), None)
    }
    fn parse(&self, data: &Value) -> Result<Record> {
        let state = data.get("work_state").ok_or("service")?;
        let rating = data.get("rating").ok_or("service")?;
        let time = data.get("playtime").ok_or("service")?;
        Ok(Record {
            status: serde_json::from_value(state["state"].clone()).map_err(|_| "service")?,
            minutes: time["minutes"].as_u64(),
            score: score(&rating["overall"]),
            comment: string(&rating["short_summary"]),
            recommend: string(&rating["recommend"]),
            spoiler: string(&rating["spoiler_level"]),
            aspects: rating["aspect_scores"].clone(),
            completion: string(&state["completion"]),
            ..Record::default()
        })
    }
    fn plan(
        &self,
        id: &str,
        current: &Record,
        change: Change,
        minutes: Option<u64>,
    ) -> Result<Option<Write>> {
        let mut body = json!({});
        let method = Method::PUT;
        let path = match change {
            Change::Minutes => {
                let n = minutes.ok_or("tracking")?;
                if n <= current.minutes.unwrap_or_default() {
                    return Ok(None);
                }
                if n > 60_000 {
                    return Err("duration");
                }
                body["minutes"] = json!(n);
                format!("/playtimes/{id}")
            }
            Change::Status { status, .. } => {
                body["state"] = json!(status);
                if status != Status::Wish
                    && let Some(c) = &current.completion
                {
                    body["completion"] = json!(c);
                }
                format!("/work-states/{id}")
            }
            Change::Rating {
                score: s @ 10..=100,
                recommend,
                comment,
                spoiler,
            } => {
                let rec = recommend
                    .as_ref()
                    .or(current.recommend.as_ref())
                    .ok_or("invalid")?;
                if !matches!(
                    rec.as_str(),
                    "strong_no" | "no" | "neutral" | "yes" | "strong_yes"
                ) {
                    return Err("invalid");
                }
                body["overall"] = json!((s + 5) / 10);
                body["recommend"] = json!(rec);
                if !current.aspects.is_null() {
                    body["aspect_scores"] = current.aspects.clone()
                }
                let level = if comment.is_some() {
                    spoiler.as_ref()
                } else {
                    current.spoiler.as_ref()
                };
                if let Some(level) = level {
                    if !matches!(level.as_str(), "none" | "portion" | "serious") {
                        return Err("invalid");
                    }
                    body["spoiler_level"] = json!(level);
                }
                if let Some(text) = comment.as_ref().or(current.comment.as_ref()) {
                    if text.chars().count() > 2000 {
                        return Err("invalid");
                    }
                    body["short_summary"] = json!(text);
                }
                format!("/ratings/{id}")
            }
            _ => return Err("invalid"),
        };
        Ok(Some(Write { method, path, body }))
    }
}

impl Adapter for Bangumi {
    fn fetch(&self, session: &Session, work: &str) -> Result<Value> {
        session.call(
            Method::GET,
            &format!("/users/{}/collections/{work}", session.id),
            None,
        )
    }
    fn parse(&self, data: &Value) -> Result<Record> {
        if data.is_null() {
            return Ok(Record::default());
        }
        Ok(Record {
            status: Some(status(&BG, &data["type"]).ok_or("service")?),
            score: score(&data["rate"]),
            comment: string(&data["comment"]),
            private: Some(data["private"].as_bool().ok_or("service")?),
            ..Record::default()
        })
    }
    fn plan(
        &self,
        id: &str,
        current: &Record,
        change: Change,
        _minutes: Option<u64>,
    ) -> Result<Option<Write>> {
        let mut body = json!({});
        match change {
            Change::Status { status, private } => {
                body["type"] = json!(code(&BG, status));
                if current.status.is_none() {
                    body["private"] = json!(private)
                }
            }
            Change::Rating {
                score: s @ 10..=100,
                comment,
                ..
            } if current.status.is_some() => {
                body["rate"] = json!((s + 5) / 10);
                if let Some(text) = comment {
                    body["comment"] = json!(text)
                }
            }
            _ => return Err("invalid"),
        }
        let method = if current.status.is_none() {
            Method::POST
        } else {
            Method::PATCH
        };
        let path = format!("/users/-/collections/{id}");
        Ok(Some(Write { method, path, body }))
    }
}

fn valid_date(value: &str) -> bool {
    value.len() == 10 && chrono::NaiveDate::parse_from_str(value, "%Y-%m-%d").is_ok()
}

impl Adapter for Vndb {
    fn fetch(&self, session: &Session, work: &str) -> Result<Value> {
        session.call(
            Method::POST,
            "/ulist",
            Some(&json!({
                "user":session.id, "filters":["id","=",work], "results":1,
                "fields":"id,vote,started,finished,labels.id,notes",
            })),
        )
    }
    fn parse(&self, data: &Value) -> Result<Record> {
        let Some(row) = data["results"].as_array().ok_or("service")?.first() else {
            return Ok(Record::default());
        };
        let mut labels: Vec<_> = row["labels"]
            .as_array()
            .ok_or("service")?
            .iter()
            .filter_map(|v| v["id"].as_u64())
            .collect();
        labels.sort_unstable();
        Ok(Record {
            status: labels.iter().find_map(|id| status(&VN, &json!(id))),
            labels,
            score: row["vote"].as_u64(),
            notes: string(&row["notes"]),
            started: string(&row["started"]),
            finished: string(&row["finished"]),
            ..Record::default()
        })
    }
    fn plan(
        &self,
        id: &str,
        current: &Record,
        change: Change,
        _minutes: Option<u64>,
    ) -> Result<Option<Write>> {
        let mut body = json!({});
        match change {
            Change::Status { status, .. } => {
                let label = code(&VN, status) as u64;
                body["labels_set"] = json!([label]);
                let unset: Vec<_> = current
                    .labels
                    .iter()
                    .copied()
                    .filter(|i| (1..=5).contains(i) && *i != label)
                    .collect();
                if !unset.is_empty() {
                    body["labels_unset"] = json!(unset)
                }
            }
            Change::Rating {
                score: s @ 10..=100,
                comment: None,
                ..
            } => body["vote"] = json!(s),
            Change::Notes { notes } => body["notes"] = json!(notes),
            Change::Dates { started, finished } => {
                if started.is_none() && finished.is_none() {
                    return Err("invalid");
                }
                if let Some(date) = &started {
                    if !valid_date(date) {
                        return Err("invalid");
                    }
                    body["started"] = json!(date);
                }
                if let Some(date) = &finished {
                    if !valid_date(date) {
                        return Err("invalid");
                    }
                    body["finished"] = json!(date);
                }
                if let (Some(from), Some(to)) = (
                    started.or_else(|| current.started.clone()),
                    finished.or_else(|| current.finished.clone()),
                ) && from > to
                {
                    return Err("invalid");
                }
            }
            _ => return Err("invalid"),
        }
        let method = Method::PATCH;
        let path = format!("/ulist/{id}");
        Ok(Some(Write { method, path, body }))
    }
}

impl Session {
    pub(super) fn read(&self, work: &str) -> Result<Record> {
        let api = adapter(self.source);
        api.parse(&api.fetch(self, work)?)
    }

    pub(super) fn write(
        &self,
        id: &str,
        current: &Record,
        change: Change,
        minutes: Option<u64>,
    ) -> Result<()> {
        if let Some(w) = adapter(self.source).plan(id, current, change, minutes)? {
            self.call(w.method, &w.path, Some(&w.body))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rate(score: u64) -> Change {
        Change::Rating {
            score,
            recommend: None,
            comment: None,
            spoiler: None,
        }
    }

    // spec: HOST-VNDB-7
    #[test]
    fn nextmoe_preserves_the_remainder_of_a_public_rating() {
        let row = adapter(Source::Nextmoe).parse(&json!({
            "rating":{"overall":6,"short_summary":"original","recommend":"yes","spoiler_level":"serious","aspect_scores":{"art":9}},
            "work_state":{"state":"done","completion":"main"},"playtime":{"minutes":90}
        })).unwrap();
        let write = |change| {
            adapter(Source::Nextmoe)
                .plan("1", &row, change, None)
                .unwrap()
                .unwrap()
        };
        let w = write(rate(85));
        assert_eq!(w.path, "/ratings/1");
        assert_eq!(
            w.body,
            json!({"overall":9,"short_summary":"original","recommend":"yes","spoiler_level":"serious","aspect_scores":{"art":9}})
        );
        assert_eq!(
            write(Change::Status {
                status: Status::Doing,
                private: false
            })
            .body,
            json!({"state":"doing","completion":"main"})
        );
        assert_eq!(
            write(Change::Status {
                status: Status::Wish,
                private: false
            })
            .body,
            json!({"state":"wish"})
        );
    }

    // spec: HOST-VNDB-7
    #[test]
    fn minutes_only_advance_with_tracking_enabled() {
        let row = Record {
            minutes: Some(30),
            ..Default::default()
        };
        let sync = |n| adapter(Source::Nextmoe).plan("2", &row, Change::Minutes, n);
        assert!(sync(None).is_err());
        assert!(sync(Some(29)).unwrap().is_none());
        assert!(sync(Some(30)).unwrap().is_none());
        assert_eq!(sync(Some(31)).unwrap().unwrap().body, json!({"minutes":31}));
        assert!(sync(Some(60001)).is_err());
    }

    // spec: HOST-VNDB-7
    #[test]
    fn bangumi_creation_requires_status_and_edits_are_sparse() {
        let mut row = Record::default();
        assert!(
            adapter(Source::Bangumi)
                .plan("1", &row, rate(70), None)
                .is_err()
        );
        let w = adapter(Source::Bangumi)
            .plan(
                "1",
                &row,
                Change::Status {
                    status: Status::Doing,
                    private: true,
                },
                None,
            )
            .unwrap()
            .unwrap();
        assert_eq!(w.method, Method::POST);
        assert_eq!(w.body, json!({"type":3,"private":true}));
        row = adapter(Source::Bangumi)
            .parse(&json!({"type":3,"private":true,"comment":"keep","rate":7}))
            .unwrap();
        assert_eq!(row.status, Some(Status::Doing));
        let w = adapter(Source::Bangumi)
            .plan("1", &row, rate(84), None)
            .unwrap()
            .unwrap();
        assert_eq!(w.method, Method::PATCH);
        assert_eq!(w.body, json!({"rate":8}));
    }

    // spec: HOST-VNDB-7
    #[test]
    fn vndb_never_copies_a_review_into_list_notes_or_replaces_custom_labels() {
        let row = adapter(Source::Vndb).parse(
            &json!({"results":[{"labels":[{"id":12},{"id":1},{"id":7}],"vote":86,"notes":"memo"}]}),
        )
        .unwrap();
        assert_eq!(row.status, Some(Status::Doing));
        let write = |change| adapter(Source::Vndb).plan("v1", &row, change, None);
        assert_eq!(write(rate(95)).unwrap().unwrap().body, json!({"vote":95}));
        assert_eq!(
            write(Change::Status {
                status: Status::Done,
                private: false
            })
            .unwrap()
            .unwrap()
            .body,
            json!({"labels_set":[2],"labels_unset":[1]})
        );
        assert!(
            write(Change::Dates {
                started: Some("2025-02-29".into()),
                finished: None
            })
            .is_err()
        );
        assert!(write(rate(101)).is_err());
    }
}
