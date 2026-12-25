//! The jobs waiting, running and failed. Finished ones are in the gallery.

use std::path::PathBuf;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::Request;
use super::store::Store;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum State {
    Waiting,
    Running,
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Job {
    pub id: u64,
    pub request: Request,
    pub state: State,
}

/// How many jobs may go ahead of an earlier one because their model is loaded already.
const AHEAD: u32 = 4;

#[derive(Debug, Default)]
pub struct Queue {
    pub jobs: Vec<Job>,
    last_id: u64,
    /// The model the last job used, and how many have gone ahead since the first in line last did.
    loaded: Option<&'static str>,
    ahead: u32,
}

impl Queue {
    pub fn add(&mut self, request: Request) -> u64 {
        self.last_id += 1;
        self.jobs.push(Job { id: self.last_id, request, state: State::Waiting });
        self.last_id
    }

    pub fn get(&self, id: u64) -> Option<&Job> {
        self.jobs.iter().find(|j| j.id == id)
    }

    pub fn running(&self) -> Option<&Job> {
        self.jobs.iter().find(|j| j.state == State::Running)
    }

    pub fn waiting(&self) -> usize {
        self.jobs.iter().filter(|j| j.state == State::Waiting).count()
    }

    /// Starts the next job, if none is running: the first in line, or a few places back one
    /// whose model is loaded, as loading one takes longer than many jobs do.
    pub fn start_next(&mut self) -> Option<Job> {
        if self.running().is_some() {
            return None;
        }
        let first = self.jobs.iter().position(|j| j.state == State::Waiting)?;
        let same = self.jobs.iter().position(|j| j.state == State::Waiting && j.request.task.model_family().is_some() && j.request.task.model_family() == self.loaded);
        let at = same.filter(|_| self.ahead < AHEAD).unwrap_or(first);
        self.ahead = if at == first { 0 } else { self.ahead + 1 };
        let job = &mut self.jobs[at];
        job.state = State::Running;
        self.loaded = job.request.task.model_family().or(self.loaded);
        Some(job.clone())
    }

    /// Done ones leave the list; `Some(why)` keeps it as failed.
    pub fn finished(&mut self, id: u64, failed: Option<String>) {
        match failed {
            None => self.remove(id),
            Some(why) => {
                if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id) {
                    j.state = State::Failed(why);
                }
            }
        }
    }

    pub fn remove(&mut self, id: u64) {
        self.jobs.retain(|j| j.id != id);
    }

    pub fn retry(&mut self, id: u64) {
        if let Some(j) = self.jobs.iter_mut().find(|j| j.id == id && matches!(j.state, State::Failed(_))) {
            j.state = State::Waiting;
        }
    }

    /// Moves a waiting job one place up or down among the waiting ones.
    pub fn shift(&mut self, id: u64, up: bool) {
        let waiting: Vec<usize> = self.jobs.iter().enumerate().filter(|(_, j)| j.state == State::Waiting).map(|(i, _)| i).collect();
        let Some(at) = waiting.iter().position(|&i| self.jobs[i].id == id) else { return };
        let to = if up { at.checked_sub(1) } else { Some(at + 1).filter(|&t| t < waiting.len()) };
        if let Some(to) = to {
            self.jobs.swap(waiting[at], waiting[to]);
            // The user's order counts now, and not which model is loaded.
            self.ahead = AHEAD;
        }
    }

    fn store() -> Option<Store> {
        super::data_dir().map(|d: PathBuf| Store::at(d.join("queue.json")))
    }

    pub fn load() -> Result<Self> {
        Self::store().map_or_else(|| Ok(Self::default()), |s| Ok(Self::from_jobs(s.read()?)))
    }

    /// A job that was running when the app closed waits again.
    fn from_jobs(mut jobs: Vec<Job>) -> Self {
        for (n, j) in jobs.iter_mut().enumerate() {
            j.id = n as u64 + 1;
            if j.state == State::Running {
                j.state = State::Waiting;
            }
        }
        Self { last_id: jobs.len() as u64, jobs, ..Self::default() }
    }

    pub fn save(&self) -> Result<()> {
        Self::store().map_or(Ok(()), |s| s.change(|jobs: &mut Vec<Job>| jobs.clone_from(&self.jobs)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::studio::Task;

    fn edit() -> Request {
        Request { task: Task::Edit(Default::default()), source: Some("a.png".into()), group: None, finish: Default::default(), film: None }
    }

    fn animate() -> Request {
        Request { task: Task::Animate(Default::default()), source: Some("a.png".into()), group: None, finish: Default::default(), film: None }
    }

    #[test]
    fn jobs_for_the_loaded_model_go_first_but_not_forever() {
        let mut q = Queue::default();
        q.add(edit());
        let waits = q.add(animate());
        for _ in 0..6 {
            q.add(edit());
        }
        let mut order = Vec::new();
        while let Some(j) = q.start_next() {
            assert!(q.start_next().is_none(), "one at a time");
            order.push(j.id);
            q.finished(j.id, None);
        }
        assert_eq!(order.len(), 8);
        assert_eq!(order.iter().position(|&i| i == waits), Some(5));
    }

    #[test]
    fn the_users_order_wins() {
        let mut q = Queue::default();
        let first = q.add(edit());
        q.start_next();
        q.finished(first, None);
        let (e, a) = (q.add(edit()), q.add(animate()));
        q.shift(a, true);
        q.shift(a, true);
        assert_eq!(q.start_next().unwrap().id, a);
        q.shift(e, false);
        assert_eq!(q.waiting(), 1);
    }

    #[test]
    fn failed_jobs_stay_and_running_ones_come_back_after_a_restart() {
        let mut q = Queue::default();
        let (a, b) = (q.add(edit()), q.add(animate()));
        q.start_next();
        let text = serde_json::to_string(&q.jobs).unwrap();
        let mut back = Queue::from_jobs(serde_json::from_str(&text).unwrap());
        assert_eq!(back.waiting(), 2);
        assert_eq!(back.add(edit()), 3);
        q.finished(a, Some("no".into()));
        assert_eq!(q.get(a).unwrap().state, State::Failed("no".into()));
        assert_eq!(q.start_next().unwrap().id, b);
        q.retry(a);
        assert_eq!(q.waiting(), 1);
    }
}
