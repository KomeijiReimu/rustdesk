use super::{frame, FileDrag, Output, Transfer, Union};
use hbb_common::{tokio::task, ResultType};

#[derive(Clone, Debug)]
pub enum Action {
    Show,
    Send(Vec<String>),
    Accept(u64, String),
    Cancel(u64),
    Incoming(FileDrag),
}

impl Action {
    pub(crate) fn from_ui(action: &str, offer: &str, mut paths: Vec<String>) -> Option<Self> {
        if action == "show" && offer.is_empty() && paths.is_empty() {
            return Some(Self::Show);
        }
        if action == "send" && offer.is_empty() && !paths.is_empty() {
            return Some(Self::Send(paths));
        }
        let id = offer.parse::<u64>().ok().filter(|id| *id != 0)?;
        match (action, paths.len()) {
            ("accept", 1) => Some(Self::Accept(id, paths.pop()?)),
            ("cancel", 0) => Some(Self::Cancel(id)),
            _ => None,
        }
    }
}

pub(crate) fn cancel(id: u64) -> FileDrag {
    frame(id, Union::Cancel(true))
}

impl Transfer {
    // Only the interactive endpoint owns file handles. Directory enumeration,
    // chunk reads and sync_data must not block the CM's single-thread runtime.
    pub(crate) async fn process(&mut self, input: Action) -> ResultType<Output> {
        let mut current = std::mem::take(self);
        let (next, output) = task::spawn_blocking(move || {
            let out = match input {
                Action::Show => Output::default(),
                Action::Send(paths) => current.local("send", 0, paths),
                Action::Accept(id, path) => current.local("accept", id, vec![path]),
                Action::Cancel(id) => current.local("cancel", id, vec![]),
                Action::Incoming(frame) => current.peer(frame),
            };
            (current, out)
        }).await?;
        *self = next;
        Ok(output)
    }
}

#[cfg(test)]
mod tests {
    use super::Action;

    #[test]
    fn show_takes_neither_an_offer_nor_paths() {
        assert!(matches!(
            Action::from_ui("show", "", vec![]),
            Some(Action::Show)
        ));
        assert!(Action::from_ui("show", "1", vec![]).is_none());
        assert!(Action::from_ui("show", "", vec!["file".into()]).is_none());
    }
}
