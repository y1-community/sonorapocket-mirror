// SPDX-License-Identifier: AGPL-3.0-only

//! The login of a music folder. This player's own room plays a song of the
//! music library out of the folder it is in, and the backend may need a user
//! name and a password to read one: the speakers keep those they were given
//! to themselves. The owner is asked for them once a song needs them, for
//! one folder at a time (Sonora's libraryLogin.js).
//!
//! What was picked waits for that, and is asked for again once the folder
//! opens. A list with something else to play goes on past the song, and the
//! question comes up beside it. Where the owner would not give the login,
//! only a song they pick themselves brings the question up again.

use super::*;

/// A folder whose login is asked for.
struct Folder {
    path: String,
    server: String,
    /// The user whose login it was, or the one typed last.
    user: String,
    /// The login the backend has opens it no longer.
    refused: bool,
    /// What was wrong with the login typed last.
    wrong: Option<Key>,
}

/// An answer about what to play that waits for the login of a folder, and the
/// request it answers.
struct Held {
    folder: String,
    token: u64,
    request: Request,
    result: Result<String, String>,
}

#[derive(Default)]
pub(super) struct Logins {
    /// The first of them is the one on the page.
    folders: VecDeque<Folder>,
    /// Its page has come up.
    put: bool,
    /// Its login has been typed, and is being tried: what is asked.
    trying: Option<u64>,
    /// The folders whose login the owner would not give.
    declined: HashSet<String>,
    held: Option<Held>,
    /// The folder a notice was last about, and what it said.
    told: Option<(String, String)>,
}

impl Logins {
    /// The login of `folder` is asked for, or is about to be.
    pub(super) fn asks(&self, folder: &str) -> bool {
        self.folders.iter().any(|asked| asked.path == folder)
    }
}

/// The same answer, with the owner's own word on it.
fn declined(result: &Result<String, String>) -> Result<String, String> {
    let mut answer: serde_json::Value = serde_json::from_str(result.as_deref()?).unwrap_or_default();
    answer["declined"] = true.into();
    Ok(answer.to_string())
}

fn is_question(screen: &Screen) -> bool {
    matches!(screen, Screen::List(list) if list.kind == Kind::FolderLogin)
}

impl App {
    /// Something in the answer to `token` is in a folder that the backend can't
    /// open, and the owner is asked for its login. True where the answer waits
    /// for that.
    pub(super) fn local_wants_login(&mut self, token: u64, result: &Result<String, String>) -> bool {
        let Some(local) = self.local.as_mut().filter(|local| local.tokens.get(&token) == Some(&Ask::Stream)) else { return false };
        // (A long list is not read twice for nothing.)
        let Some(body) = result.as_ref().ok().filter(|body| body.contains("library-login")) else { return false };
        let answer: Answer = serde_json::from_str(body).unwrap_or_default();
        let asked = answer.unplayed(String::new(), answer.reason.clone());
        let Some(song) = std::iter::once(&asked).chain(&answer.passed).find(|song| song.locked() && !song.folder.is_empty()) else { return false };
        let picked = !matches!(local.steps.get(&token), Some(Asked { step: Step::Turns(_) | Step::Next, .. }));
        if picked {
            local.logins.declined.remove(&song.folder);
        }
        if local.logins.declined.contains(&song.folder) {
            return false;
        }
        if !local.logins.asks(&song.folder) {
            let refused = song.reason == "library-login-refused";
            local.logins.folders.push_back(Folder { path: song.folder.clone(), server: song.server.clone(), user: song.username.clone(), refused, wrong: None });
        }
        let request = local.question.as_ref().filter(|(asked, _)| *asked == token).map(|(_, request)| request.clone());
        let held = request.filter(|_| picked || answer.url.is_empty()).map(|request| Held { folder: song.folder.clone(), token, request, result: result.clone() });
        let waits = held.is_some();
        if waits {
            local.logins.held = held;
        }
        self.tick_logins();
        waits
    }

    /// A notice on the screen says that `folder` is locked.
    pub(super) fn local_told_of(&mut self, folder: &str) {
        let words = self.toast.clone();
        if let Some(local) = &mut self.local {
            local.logins.told = Some((folder.to_owned(), words));
        }
    }

    /// The question comes up over whatever shows, unless a game has the screen
    /// or something is being typed or set there. Left without a login, it is
    /// answered.
    pub(in crate::app) fn tick_logins(&mut self) {
        let Some(logins) = self.local.as_ref().map(|local| &local.logins).filter(|logins| !logins.folders.is_empty()) else { return };
        if logins.put {
            if !self.stack.iter().any(is_question) {
                self.local_login_over(false);
            }
            return;
        }
        if self.connecting_shown() || matches!(self.top(), Screen::Game | Screen::Entry(_) | Screen::Slider(_) | Screen::Picker(_)) {
            return;
        }
        if let Some(local) = &mut self.local {
            local.logins.put = true;
        }
        // Nothing plays yet, whatever was said of it.
        if self.toast_timed {
            self.put_toast_away();
        }
        let title = self.t(Key::FolderLoginTitle).to_owned();
        self.push(Kind::FolderLogin, title, None);
        self.dirty = true;
    }

    /// The first question is over. What waited for it is asked for again where
    /// the folder opens, and has come to nothing where the owner won't say how,
    /// unless the room wants something else by now.
    fn local_login_over(&mut self, opens: bool) {
        let Some(local) = &mut self.local else { return };
        let logins = &mut local.logins;
        (logins.put, logins.trying) = (false, None);
        let Some(folder) = logins.folders.pop_front().map(|folder| folder.path) else { return };
        let held = logins.held.take_if(|held| held.folder == folder).filter(|held| local.tokens.contains_key(&held.token));
        let told = logins.told.take_if(|told| opens && told.0 == folder);
        if !opens {
            logins.declined.insert(folder);
        }
        if told.is_some_and(|(_, words)| !self.toast_timed && self.toast == words) {
            self.put_toast_away();
        }
        match held {
            Some(held) if opens => self.requests.push(held.request),
            Some(held) => {
                self.local_takes(held.token, &declined(&held.result));
            }
            None => {}
        }
    }

    /// Whether this is the answer to the login that is being tried.
    pub(in crate::app) fn login_tried(&mut self, token: u64, result: &Result<String, String>) -> bool {
        let Some(logins) = self.local.as_mut().map(|local| &mut local.logins).filter(|logins| logins.trying == Some(token)) else { return false };
        logins.trying = None;
        let answer: serde_json::Value = result.as_ref().ok().and_then(|body| serde_json::from_str(body).ok()).unwrap_or_default();
        if answer["ok"] == true {
            self.stack.retain(|screen| !is_question(screen));
            self.local_login_over(true);
        } else if let Some(folder) = logins.folders.front_mut() {
            folder.wrong = Some(match answer["reason"].as_str().unwrap_or("") {
                "library-login-refused" => Key::FolderLoginRefused,
                "library-away" => Key::LocalLibraryAway,
                "library-closed" => Key::LocalLibraryClosed,
                "gone" => Key::FolderLoginGone,
                _ => Key::FolderLoginFailed,
            });
        }
        self.refresh(|_| false);
        true
    }

    /// The folder on the page.
    fn login_folder(&self) -> Option<&Folder> {
        self.local.as_ref()?.logins.folders.front()
    }

    /// What is asked for, or what was wrong with the login that was given.
    pub(in crate::app) fn login_prose(&self) -> String {
        let Some(folder) = self.login_folder() else { return String::new() };
        let named = |key: Key| strings::fill(self.t(key), &[("folder", &folder.path), ("server", &folder.server)]);
        match folder.wrong {
            Some(wrong) => named(wrong),
            None => format!("{}\n\n{}", named(if folder.refused { Key::FolderLoginAgain } else { Key::FolderLogin }), self.t(Key::FolderLoginKeeps)),
        }
    }

    pub(in crate::app) fn login_rows(&self) -> Vec<Entry> {
        let trying = self.local.as_ref().is_some_and(|local| local.logins.trying.is_some());
        let first = if trying { Entry::waits(self.t(Key::SigningIn)) } else { Entry::new(self.t(Key::Ok), Action::FolderLogin) };
        vec![first, Entry::new(self.t(Key::Cancel), Action::Cancel)]
    }

    /// The keyboard for the user name, or for the password after it.
    pub(in crate::app) fn open_login_field(&mut self, purpose: Purpose) {
        let named = purpose == Purpose::FolderUser;
        let label = if named { Key::FolderUser } else { Key::FolderPass };
        let mut entry = EntryScreen::new(self.t(Key::FolderLoginTitle).to_owned(), self.t(label).to_owned(), self.t(Key::Ok), self.t(Key::Space), 200);
        entry.purpose = purpose;
        if named {
            entry.text = self.login_folder().map(|folder| folder.user.clone()).unwrap_or_default();
        }
        self.stack.push(Screen::Entry(entry));
    }

    /// The user name has been typed.
    pub(in crate::app) fn login_named(&mut self, user: &str) {
        if let Some(folder) = self.local.as_mut().and_then(|local| local.logins.folders.front_mut()) {
            folder.user = user.to_owned();
        }
    }

    /// The password has been typed: the login goes to the backend, which tries
    /// it on the folder and keeps it if that opens. It is not kept here.
    pub(in crate::app) fn login_given(&mut self, password: &str) {
        let token = self.next_id;
        let Some(logins) = self.local.as_mut().map(|local| &mut local.logins) else { return };
        let Some(folder) = logins.folders.front_mut() else { return };
        folder.wrong = None;
        logins.trying = Some(token);
        let body = serde_json::json!({ "folder": folder.path, "username": folder.user, "password": password }).to_string();
        self.next_id += 1;
        self.requests.push(Request::PostFor { token, path: "/api/library/login".to_owned(), body });
        self.refresh(|_| false);
    }
}
