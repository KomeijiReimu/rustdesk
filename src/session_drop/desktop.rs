use super::{frame, FileDrag, Output, Transfer, Union};
use hbb_common::{tokio::task, ResultType};
use std::path::Path;

#[derive(Clone, Debug)]
pub enum Action {
    Show,
    Dismiss,
    Unavailable(u64),
    Send(Vec<String>),
    Place(i32, i32, Vec<String>),
    Drag(u64, u64, Vec<String>),
    Granted(u64, u64, Vec<String>),
    Accept(u64, String),
    Save(u64, String),
    Cancel(u64),
    Incoming(FileDrag),
}

impl Action {
    pub(crate) fn from_ui(action: &str, offer: &str, mut paths: Vec<String>) -> Option<Self> {
        if action == "show" && offer.is_empty() && paths.is_empty() {
            return Some(Self::Show);
        }
        if action == "dismiss" && offer.is_empty() && paths.is_empty() {
            return Some(Self::Dismiss);
        }
        if action == "send" && offer.is_empty() && !paths.is_empty() {
            return Some(Self::Send(paths));
        }
        if action == "place" && !paths.is_empty() {
            let (x, y) = offer.split_once(',')?;
            let (x, y) = (x.parse::<i32>().ok()?, y.parse::<i32>().ok()?);
            return ((x, y) != (0, 0)).then_some(Self::Place(x, y, paths));
        }
        if action == "drag" && !paths.is_empty() {
            let (token, dropped_at) = offer.split_once(',')?;
            let positive = |s: &str| s.parse::<u64>().ok().filter(|value| *value != 0);
            return Some(Self::Drag(positive(token)?, positive(dropped_at)?, paths));
        }
        let id = offer.parse::<u64>().ok().filter(|id| *id != 0)?;
        match (action, paths.len()) {
            ("accept", 1) => Some(Self::Accept(id, paths.pop()?)),
            ("save", 1) if Path::new(&paths[0]).is_absolute() => {
                Some(Self::Save(id, paths.pop()?))
            }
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
                Action::Show | Action::Dismiss | Action::Unavailable(_) | Action::Drag(..)
                | Action::Granted(0, ..) => Output::default(),
                Action::Granted(token, id, paths) => current.begin(paths, id, token),
                Action::Send(paths) => current.local("send", 0, paths),
                Action::Place(x, y, paths) => {
                    let mut output = current.local("send", 0, paths);
                    if let Some(frame) = output.frame.as_mut().filter(|f| f.has_begin()) {
                        frame.mut_begin().destination = Some(base::message_proto::FileDragPoint {
                            x, y, ..Default::default()
                        }).into();
                    }
                    output
                }
                Action::Accept(id, path) => current.local("accept", id, vec![path]),
                Action::Save(id, path) => current.local("save", id, vec![path]),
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
    use super::{Action, Transfer};

    #[tokio::test]
    async fn save_requires_one_absolute_folder_and_raw_drag_never_sends() {
        let path = std::env::current_dir().unwrap().to_str().unwrap().to_owned();
        assert!(matches!(
            Action::from_ui("save", "1", vec![path.clone()]),
            Some(Action::Save(1, folder)) if folder == path
        ));
        assert!(Action::from_ui("save", "0", vec![path.clone()]).is_none());
        assert!(Action::from_ui("save", "1", vec!["relative".into()]).is_none());
        assert!(Action::from_ui("save", "1", vec![path.clone(), path.clone()]).is_none());
        for invalid in ["0,72", "1", "1,0", "1,2,3"] {
            assert!(Action::from_ui("drag", invalid, vec![path.clone()]).is_none());
        }
        assert!(Action::from_ui("drag", "1,72", vec![]).is_none());
        let file = std::env::current_exe().unwrap();
        let drag = Action::from_ui("drag", "1,72", vec![file.to_str().unwrap().into()]).unwrap();
        assert!(matches!(drag, Action::Drag(1, 72, _)));
        let out = Transfer::default().process(drag).await.unwrap();
        assert!(out.frame.is_none() && out.event.is_none());
    }

    #[test]
    fn show_takes_neither_an_offer_nor_paths() {
        assert!(matches!(
            Action::from_ui("show", "", vec![]),
            Some(Action::Show)
        ));
        assert!(Action::from_ui("show", "1", vec![]).is_none());
        assert!(Action::from_ui("show", "", vec!["file".into()]).is_none());
        assert!(matches!(Action::from_ui("dismiss", "", vec![]), Some(Action::Dismiss)));
        assert!(Action::from_ui("dismiss", "1", vec![]).is_none());
        assert!(Action::from_ui("dismiss", "", vec!["file".into()]).is_none());
        assert!(Action::from_ui("unavailable", "1", vec![]).is_none());
    }
}
