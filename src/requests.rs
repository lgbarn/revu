//! The list behind `revu pr`: the pull and merge requests that wait for the
//! user's review, in any repository, and the other open ones of this repository.

use anyhow::{anyhow, Result};

use crate::comments::printable;
use crate::forge::{current, remote_host, Forge, Link, PrRef};
use crate::{github, gitlab};

/// How many of each kind to list. Nobody reads through more.
pub const LIST_LIMIT: usize = 50;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Request {
    pub link: Link,
    /// It belongs to the repository that revu runs in.
    pub here: bool,
    // What others wrote is safe to print.
    pub title: String,
    pub author: String,
    pub draft: bool,
    /// When it last changed, in seconds since 1970, or 0.
    pub updated: i64,
}

impl Request {
    /// `None` when `url` does not lead to one, as nothing could open it.
    pub fn new(
        url: &str,
        title: Option<&str>,
        author: Option<&str>,
        draft: bool,
        updated: Option<&str>,
    ) -> Option<Self> {
        let title = printable(title.unwrap_or_default().trim());
        Some(Self {
            link: url.parse().ok()?,
            here: false,
            title: if title.is_empty() {
                "(no title)".to_string()
            } else {
                title
            },
            author: printable(author.unwrap_or("ghost")),
            draft,
            updated: updated.and_then(seconds).unwrap_or_default(),
        })
    }

    /// `#12` or `!12`, with its repository in front when that is another one.
    pub fn name(&self) -> String {
        let sign = match self.link.forge {
            Forge::GitHub => '#',
            Forge::GitLab => '!',
        };
        let number = self.link.number;
        if self.here {
            return format!("{sign}{number}");
        }
        format!("{}{sign}{number}", self.link.repo.path)
    }

    /// What opens it.
    pub fn reference(&self) -> PrRef {
        if self.here {
            // The remote may have another name for the host than the link.
            PrRef::Number(self.link.number)
        } else {
            PrRef::Link(self.link.clone())
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Requests {
    pub waiting: Vec<Request>,
    /// The other open ones here. `None` outside of a repository.
    pub open: Option<Vec<Request>>,
    /// What is missing from the lists.
    pub notes: Vec<String>,
}

impl Requests {
    /// Ask the host of this repository. Outside of one, ask both, and be content
    /// with the one that the user is signed in to.
    pub fn load() -> Result<Self> {
        if remote_host().is_some() {
            let forge = current()?;
            let (waiting, open) = std::thread::scope(|scope| {
                let waiting = scope.spawn(|| waiting_on(forge));
                let open = match forge {
                    Forge::GitHub => github::open_requests(),
                    Forge::GitLab => gitlab::open_requests(),
                };
                (waiting.join().unwrap_or_else(|_| stopped()), open)
            });
            let open = open.map_err(|error| forge.explain(None, error))?;
            return Ok(Self::new(waiting, Some(open)));
        }
        let (github, gitlab) = std::thread::scope(|scope| {
            let github = scope.spawn(|| waiting_on(Forge::GitHub));
            let gitlab = waiting_on(Forge::GitLab);
            (github.join().unwrap_or_else(|_| stopped()), gitlab)
        });
        match (github, gitlab) {
            (Ok(mut github), Ok(gitlab)) => {
                github.extend(gitlab);
                Ok(Self::new(Ok(github), None))
            }
            (Ok(waiting), Err(_)) | (Err(_), Ok(waiting)) => Ok(Self::new(Ok(waiting), None)),
            (Err(github), Err(gitlab)) => Err(anyhow!(
                "run this in a clone, or give it a link. Without either it asks the usual \
                 host, which failed:\nGitHub: {github:#}\nGitLab: {gitlab:#}"
            )),
        }
    }

    fn new(waiting: Result<Vec<Request>>, mut open: Option<Vec<Request>>) -> Self {
        let mut notes = Vec::new();
        let mut waiting = waiting.unwrap_or_else(|error| {
            let error = printable(&format!("{error:#}"));
            notes.push(format!("what waits for your review did not load: {error}"));
            Vec::new()
        });
        for here in open.iter_mut().flatten() {
            here.here = true;
        }
        for request in &mut waiting {
            let mut open = open.iter().flatten();
            request.here = open.any(|here| here.link.repo == request.link.repo);
        }
        if let Some(open) = &mut open {
            if open.len() >= LIST_LIMIT {
                notes.push(format!("only the {LIST_LIMIT} newest are listed"));
            }
            open.retain(|here| waiting.iter().all(|other| other.link != here.link));
        }
        Self {
            waiting,
            open,
            notes,
        }
    }

    /// The lists with their headings.
    pub fn sections(&self) -> Vec<(&'static str, &[Request])> {
        let mut sections = vec![("Waiting for your review", &self.waiting[..])];
        if let Some(open) = &self.open {
            let heading = if self.waiting.iter().any(|request| request.here) {
                "Others open in this repository"
            } else {
                "Open in this repository"
            };
            sections.push((heading, open));
        }
        sections
    }
}

fn waiting_on(forge: Forge) -> Result<Vec<Request>> {
    match forge {
        Forge::GitHub => github::waiting_requests(),
        Forge::GitLab => gitlab::waiting_requests(),
    }
}

fn stopped() -> Result<Vec<Request>> {
    Err(anyhow!("loading stopped unexpectedly"))
}

/// Read `2026-12-29T10:09:04.123+01:00`, the one form in which both hosts give a
/// time, as seconds since 1970.
fn seconds(time: &str) -> Option<i64> {
    let number = |from: usize, to: usize| time.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let clock = number(11, 13)? * 3600 + number(14, 16)? * 60 + number(17, 19)?;
    let zone = time
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.split_at_checked(1) {
        Some((sign @ ("+" | "-"), offset)) => {
            let part = |from: usize| offset.get(from..from + 2)?.parse::<i64>().ok();
            let seconds = part(0)? * 3600 + part(3).unwrap_or(0) * 60;
            if sign == "+" {
                seconds
            } else {
                -seconds
            }
        }
        _ => 0,
    };
    // Count from March, so that the leap day is the last one of its year.
    let months = (month + 9).rem_euclid(12);
    let year = if month <= 2 { year - 1 } else { year };
    let leap_days = year.div_euclid(4) - year.div_euclid(100) + year.div_euclid(400);
    let days = year * 365 + leap_days + (months * 153 + 2) / 5 + day - 1 - 719_468;
    Some(days * 86_400 + clock - offset)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(url: &str) -> Request {
        Request::new(url, Some("Pin the runner"), Some("dana"), false, None).unwrap()
    }

    #[test]
    fn times_of_both_hosts_are_read() {
        assert_eq!(seconds("1970-01-01T00:00:00Z"), Some(0));
        assert_eq!(seconds("2000-02-29T12:00:00Z"), Some(951_825_600));
        let expected = Some(1_798_538_944);
        assert_eq!(seconds("2026-12-29T10:09:04Z"), expected);
        assert_eq!(seconds("2026-12-29T10:09:04.123Z"), expected);
        assert_eq!(seconds("2026-12-29T11:09:04.123+01:00"), expected);
        assert_eq!(seconds("2026-12-29T04:39:04-05:30"), expected);
        for wrong in ["", "yesterday", "2026-12-29", "2026-12-29T10:0é:04Z"] {
            assert_eq!(seconds(wrong), None);
        }
    }

    #[test]
    fn a_request_is_listed_once_and_named_by_where_it_is() {
        let app = "https://git.corp.test/team/app/-/merge_requests/7";
        let next = "https://git.corp.test/team/app/-/merge_requests/8";
        let infra = "https://git.corp.test/ops/infra/tf/-/merge_requests/7";
        let waiting = vec![request(app), request(infra)];
        let open = Some(vec![request(app), request(next)]);
        let requests = Requests::new(Ok(waiting), open);
        let names =
            |requests: &[Request]| -> Vec<String> { requests.iter().map(Request::name).collect() };
        assert_eq!(names(&requests.waiting), ["!7", "ops/infra/tf!7"]);
        assert_eq!(names(requests.open.as_ref().unwrap()), ["!8"]);
        assert_eq!(requests.waiting[0].reference().to_string(), "7");
        assert_eq!(requests.waiting[1].reference().to_string(), infra);
        assert!(requests.notes.is_empty());
    }

    #[test]
    fn the_open_ones_show_even_if_the_others_do_not_load() {
        let url = "https://github.com/acme/app/pull/3";
        let requests = Requests::new(Err(anyhow!("no \x1b[31mrights")), Some(vec![request(url)]));
        assert_eq!(requests.open.unwrap().len(), 1);
        assert!(requests.notes[0].ends_with("did not load: no [31mrights"));
    }

    #[test]
    fn what_others_wrote_cannot_reach_the_terminal() {
        let url = "https://github.com/acme/app/pull/3";
        let title = Some("\x1b]0;x\x07Fix\u{202e}\nit");
        let request = Request::new(url, title, Some("a\u{200b}b"), true, None).unwrap();
        assert_eq!(request.title, "]0;xFix<U+202E> it");
        assert_eq!(request.author, "a<U+200B>b");
        assert!(Request::new("https://github.com/acme/app", None, None, false, None).is_none());
    }
}
