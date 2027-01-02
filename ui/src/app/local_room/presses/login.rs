// SPDX-License-Identifier: AGPL-3.0-only

//! The login of a music folder: it is asked for once for all that waits for
//! it, opens the folder for what was picked, and is not asked for again by a
//! list going on by itself once the owner has said no (after Sonora's
//! libraryLogin.check).

use super::*;
use serde_json::{Value, json};

const NAS: &str = "//NAS/music";
const HIGH_TIDE: &str = r#"{"uri":"x-file-cifs://NAS/music/high-tide.flac","title":"High Tide"}"#;
const LOGIN: &str = "/api/library/login";

/// A song of a folder that the backend can't open, and why.
fn locked(folder: &str, title: &str, reason: &str) -> Value {
    json!({ "title": title, "reason": reason, "service": "", "folder": folder, "server": folder[2..].split('/').next(), "username": "" })
}

/// That is all there is to an answer.
fn nothing(mut why: Value) -> Value {
    why["url"] = "".into();
    why
}

/// Song `n` plays, and the one before it was passed over.
fn past(n: usize, folder: &str) -> Value {
    let mut answer = song(n);
    answer["passed"] = json!([locked(folder, &format!("Song {}", n - 1), "library-login")]);
    answer
}

fn high_tide() -> Value {
    json!({ "url": "/api/stream/audio/f", "service": "", "track": { "id": "x-file-cifs://NAS/music/high-tide.flac", "title": "High Tide", "duration": 200 } })
}

impl Room {
    /// Song `at` of an album plays, in a house whose speakers are there.
    fn house(at: usize) -> Room {
        let mut room = Room::begun("NORMAL", at);
        room.app.skip_boot();
        room.app.event(Event::Online(true));
        room.app.event(Event::Snapshot(Box::new(crate::sample::state())));
        room.settle();
        room.forget();
        room
    }

    fn key(&mut self, input: Input) {
        self.app.input(input);
        self.settle();
        self.passes(0.1);
    }

    fn picks_high_tide(&mut self) {
        self.press("source", HIGH_TIDE);
    }

    fn last(&mut self, answer: &Value) {
        self.reply(self.sent.len() - 1, answer);
    }

    /// What the page in front asks or says, if it is the one about a login.
    fn question(&self) -> Option<String> {
        match self.app.top() {
            Screen::List(list) if list.kind == Kind::FolderLogin => Some(self.app.login_prose()),
            _ => None,
        }
    }

    /// The rows of that page, and the one the wheel is on.
    fn rows(&self) -> (Vec<&str>, usize) {
        let Screen::List(list) = self.app.top() else { panic!("a page with rows") };
        (list.entries.iter().map(|e| e.title.as_str()).collect(), list.drum.focus())
    }

    fn typing(&self) -> (Purpose, &str) {
        let Screen::Entry(entry) = self.app.top() else { panic!("the keyboard") };
        (entry.purpose, &entry.text)
    }

    fn types(&mut self, text: &str) {
        let Some(Screen::Entry(entry)) = self.app.stack_top_mut() else { panic!("the keyboard") };
        entry.text = text.to_owned();
        self.done();
    }

    fn done(&mut self) {
        crate::tests::press_done(&mut self.app);
        self.settle();
        self.passes(0.1);
    }

    /// The login is typed, with a password that is made up as this runs. Its
    /// spaces belong to it.
    fn gives(&mut self, user: &str) -> String {
        self.key(Input::Select);
        self.types(user);
        let password = format!(" {:x} ", std::process::id());
        self.types(&password);
        password
    }
}

#[test]
fn a_song_in_a_locked_folder_plays_once_its_login_is_given() {
    let mut room = Room::house(0);
    room.picks_high_tide();
    room.last(&nothing(locked(NAS, "", "library-login")));
    assert_eq!(room.question().unwrap(), "To play songs from //NAS/music on this device, enter the username and password that open the folder.\n\nSonora keeps them, encrypted, for as long as this folder is in your music library.");
    assert_eq!(room.rows(), (vec!["OK", "Cancel"], 0));
    room.is("Song 0", PLAYS, "what played goes on meanwhile");
    assert!(!room.app.local_waits(), "and the player may sleep");
    let password = room.gives(" sam ");
    let (_, path, body) = room.sent[1].clone();
    assert_eq!((path.as_str(), body), (LOGIN, json!({ "folder": NAS, "username": "sam", "password": password })));
    assert_eq!(room.rows(), (vec![room.app.t(Key::SigningIn), "Cancel"], 0));
    assert_eq!(room.sent.len(), 2, "nothing else is asked until the folder opens");
    room.last(&json!({ "ok": true }));
    assert!(room.question().is_none());
    assert_eq!(room.sent[2], room.sent[0], "then the same is");
    room.last(&high_tide());
    room.is("High Tide", PLAYS, "");
    assert_eq!(room.app.controlled().unwrap().transport.source, "library_track");
    assert_eq!(room.told(), "");
    assert_eq!(room.sent.len(), 3);
}

#[test]
fn a_login_that_does_not_open_the_folder_can_be_typed_again() {
    let mut room = Room::house(0);
    room.picks_high_tide();
    room.last(&nothing(locked(NAS, "", "library-login")));
    for (reason, says) in [
        ("library-login-refused", "NAS did not accept that username and password."),
        ("library-away", "NAS did not answer. Check that the computer or drive with your music is on."),
        ("library-closed", "NAS only shares its files encrypted, which Sonora cannot read."),
        ("gone", "NAS no longer has this folder."),
        ("unknown", "Sonora did not get an answer. Try again."),
    ] {
        room.gives("sam");
        room.last(&json!({ "ok": false, "reason": reason }));
        assert_eq!(room.question().unwrap(), says);
        assert_eq!(room.rows(), (vec!["OK", "Cancel"], 0));
        // The name is there as it was typed, and the password is not. Out of
        // that is the name again.
        room.key(Input::Select);
        assert_eq!(room.typing(), (Purpose::FolderUser, "sam"));
        room.done();
        assert_eq!(room.typing(), (Purpose::FolderPass, ""));
        room.key(Input::Home);
        assert_eq!(room.typing(), (Purpose::FolderUser, "sam"));
        room.key(Input::Home);
    }
    // The backend knows of no such folder, or is not there.
    room.gives("sam");
    room.unknown_login();
    assert_eq!(room.question().unwrap(), "Sonora did not get an answer. Try again.");
    assert_eq!(room.told(), "", "the page says it");
    room.gives("sam");
    room.last(&json!({ "ok": true }));
    room.last(&high_tide());
    room.is("High Tide", PLAYS, "");
}

impl Room {
    /// The login typed last comes to an error.
    fn unknown_login(&mut self) {
        let (token, path, _) = self.sent.last().unwrap().clone();
        self.app.event(Event::Failed(crate::model::Failure { token: Some(token), status: 404, path, ..Default::default() }));
        self.app.event(Event::Reply { token, result: Err("404".to_owned()) });
        self.settle();
    }
}

#[test]
fn a_login_that_opens_its_folder_no_longer_is_asked_for_anew() {
    let mut room = Room::house(0);
    room.picks_high_tide();
    let mut answer = nothing(locked(NAS, "", "library-login-refused"));
    answer["username"] = "sam".into();
    room.last(&answer);
    assert!(room.question().unwrap().starts_with("NAS no longer accepts the username and password Sonora has for //NAS/music. Enter the ones that open it now."));
    room.key(Input::Select);
    assert_eq!(room.typing(), (Purpose::FolderUser, "sam"));
}

#[test]
fn a_login_that_is_not_given_leaves_the_room_as_it_was() {
    for no in [Input::Back, Input::Home, Input::Select] {
        let mut room = Room::house(0);
        room.picks_high_tide();
        room.last(&nothing(locked(NAS, "", "library-login")));
        if no == Input::Select {
            room.key(Input::WheelClockwise);
        }
        room.key(no);
        assert_eq!(room.app.stack.len(), 1, "{no:?}");
        room.is("Song 0", PLAYS, "what played goes on");
        assert_eq!(room.told(), "", "whoever said no knows why");
        // Picked once more, it asks once more.
        room.picks_high_tide();
        room.last(&nothing(locked(NAS, "", "library-login")));
        assert!(room.question().is_some());
        // No is an answer while a login is being tried, too, and what comes
        // of that changes nothing.
        room.gives("sam");
        room.key(Input::Back);
        room.is("Song 0", PLAYS, "");
        let asked = room.sent.len();
        room.last(&json!({ "ok": true }));
        assert_eq!((room.sent.len(), room.app.stack.len()), (asked, 1));
        room.is("Song 0", PLAYS, "");
    }
}

#[test]
fn a_list_goes_on_past_a_locked_song_and_asks_beside_it() {
    let mut room = Room::house(0);
    room.ends();
    room.last(&past(2, NAS));
    room.is("Song 2", PLAYS, "it waits for nothing");
    assert!(room.question().is_some());
    assert_eq!(room.told(), "", "the question is enough");
    room.key(Input::Back);
    assert_eq!(room.told(), "");
    // From now on such a song is told of by name, once, and not asked about.
    room.ends();
    room.last(&past(4, NAS));
    assert!(room.question().is_none());
    let told = room.told();
    assert!(told.contains("Song 3") && told.ends_with("Its music folder needs a username and password."), "{told}");
    room.ends();
    room.last(&past(6, NAS));
    assert_eq!(room.told(), "");
    // One that is picked from the list is asked about again, and plays.
    room.pick(5);
    room.last(&nothing(locked(NAS, "Song 5", "library-login")));
    room.is("Song 5", COMING, "");
    room.gives("sam");
    room.last(&json!({ "ok": true }));
    room.answer(room.sent.len() - 1);
    room.is("Song 5", PLAYS, "");
}

#[test]
fn a_list_with_nothing_else_waits_for_the_login() {
    let mut room = Room::house(5);
    room.ends();
    room.last(&nothing(locked(NAS, "Song 6", "library-login")));
    assert!(room.question().is_some());
    room.gives("sam");
    room.last(&json!({ "ok": true }));
    assert_eq!(room.sent.last().unwrap(), &room.sent[0]);
    room.last(&song(6));
    room.is("Song 6", PLAYS, "");
    // Not given, it is told of by name, as nobody picked it, and the room
    // stops where a list that has come to its end does.
    room.forget();
    room.ends();
    room.last(&nothing(locked(NAS, "Song 7", "library-login")));
    room.key(Input::Back);
    assert!(room.told().contains("Song 7"));
    assert_ne!(room.at().1, PLAYS);
}

#[test]
fn a_notice_about_the_folder_goes_once_it_opens() {
    let mut room = Room::house(0);
    room.ends();
    room.last(&past(2, NAS));
    room.key(Input::Back);
    for opens in [false, true] {
        room.app.local.as_mut().unwrap().refusing.clear();
        room.ends();
        room.last(&past(4, NAS));
        assert!(room.app.toast.contains("Song 3"));
        room.pick(5);
        room.last(&nothing(locked(NAS, "Song 5", "library-login")));
        room.gives("sam");
        room.last(&json!({ "ok": opens, "reason": "library-login-refused" }));
        assert_eq!(room.app.toast.is_empty(), opens, "{}", room.app.toast);
        room.app.put_toast_away();
        room.key(Input::Home);
    }
}

#[test]
fn one_folder_is_asked_about_at_a_time() {
    let mut room = Room::house(0);
    room.ends();
    room.last(&past(2, NAS));
    room.ends();
    room.last(&past(4, "//SERVER/tapes"));
    room.ends();
    room.last(&past(6, NAS));
    assert!(room.question().unwrap().contains(NAS));
    assert_eq!(room.app.stack.len(), 2);
    room.gives("sam");
    let (tried, sent) = (room.sent.last().unwrap().2["folder"].clone(), room.sent.len());
    assert_eq!(tried, NAS);
    room.last(&json!({ "ok": true }));
    room.passes(0.1);
    assert!(room.question().unwrap().contains("//SERVER/tapes"));
    assert_eq!((room.app.stack.len(), room.sent.len()), (2, sent), "nothing waited for it");
    room.key(Input::Select);
    assert_eq!(room.typing().1, "", "another folder's user is another");
    room.key(Input::Home);
    room.key(Input::Home);
    assert_eq!(room.app.stack.len(), 1);
    assert_eq!(room.sent.len(), sent);
}

#[test]
fn the_question_does_not_come_up_over_something_being_typed() {
    let mut room = Room::house(0);
    room.ends();
    room.app.open_account_field(Purpose::AccountEmail);
    room.last(&past(2, NAS));
    room.passes(3.0);
    assert!(matches!(room.app.top(), Screen::Entry(_)) && room.question().is_none());
    assert_eq!(room.told(), "", "it is asked as soon as that is done");
    room.key(Input::Home);
    assert!(room.question().is_some());
}

#[test]
fn what_is_picked_meanwhile_is_what_plays() {
    let mut room = Room::house(0);
    room.picks_high_tide();
    room.last(&nothing(locked(NAS, "", "library-login")));
    room.pick(1);
    room.answer(room.sent.len() - 1);
    room.is("Song 1", PLAYS, "");
    room.gives("sam");
    let asked = room.sent.len();
    room.last(&json!({ "ok": true }));
    assert_eq!(room.sent.len(), asked, "the login is kept, and nothing is asked for again");
    room.is("Song 1", PLAYS, "");
    // Paused meanwhile, what was picked comes in paused.
    room.picks_high_tide();
    room.last(&nothing(locked(NAS, "", "library-login")));
    room.pause();
    room.gives("sam");
    room.last(&json!({ "ok": true }));
    room.last(&high_tide());
    room.is("High Tide", PAUSED, "");
    assert!(!room.sounds());
}

#[test]
fn a_server_that_is_away_is_told_of_once() {
    let mut room = Room::house(0);
    let away = |n: usize| {
        let mut answer = past(n, NAS);
        answer["passed"][0]["reason"] = "library-away".into();
        answer
    };
    room.ends();
    room.last(&away(2));
    assert!(room.question().is_none());
    let told = room.told();
    assert!(told.contains("Song 1") && told.ends_with("NAS did not answer. Check that the computer or drive with your music is on."), "{told}");
    room.ends();
    room.last(&away(4));
    assert_eq!(room.told(), "");
    // One that is picked says so on a page.
    room.picks_high_tide();
    room.last(&nothing(locked(NAS, "", "library-away")));
    let Screen::List(list) = room.app.top() else { panic!("a page says why") };
    assert!(matches!(&list.kind, Kind::LocalRefused(why) if why.starts_with("NAS did not answer.")), "{:?}", list.kind);
    // A list whose songs are all there asks once more before it says so.
    let mut room = Room::house(0).on_wifi();
    let mut away = nothing(locked(NAS, "Song 1", "library-away"));
    away["session"] = "S".into();
    room.ends();
    room.last(&away);
    room.passes(1.0);
    assert_eq!((room.sent.len(), room.told()), (1, String::new()));
    room.passes(3.0);
    assert_eq!(room.sent.len(), 2);
    room.last(&away);
    room.passes(0.1);
    assert!(room.told().contains("NAS did not answer."));
}
