//! Web media in the Inspector: what is open, what the user allowed, and the card that asks
//! before anything connects. The Inspector draws the content itself with its usual views.
use crate::commands::Action;
use crate::config::Config;
use crate::fs::playlist::{HOST_LIMIT, Source};
use crate::fs::web::{
    Address, Client, DOWNLOAD_LIMIT, Fetched, REDIRECT_LIMIT, Stop, WebAccess, keeps_redirecting,
};
use crate::ui::{Shared, Theme};
use egui::{Rect, RichText, vec2};
use egui_phosphor::regular as ph;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};

type Answer = Result<Fetched, String>;

/// The web address shown in the Inspector.
pub struct Item {
    pub address: Address,
    pub step: Step,
    /// What it connects to: the server of the address, and others that a stream names.
    pub hosts: Vec<String>,
    /// It turned out to be a stream, so there is nothing to find out anymore.
    stream: bool,
    /// How often one server led to the next.
    moves: usize,
    /// Web media was turned off while it was open. Turned on again, it waits for a click.
    pub stopped: bool,
}

pub enum Step {
    /// Not connected: waiting for the user.
    Ask,
    Loading {
        answer: Arc<Mutex<Option<Answer>>>,
        _stop: StopOnDrop,
    },
    Ready(Answer),
}

/// Ends the download when nothing waits for it anymore.
pub struct StopOnDrop(Stop);

impl Drop for StopOnDrop {
    fn drop(&mut self) {
        self.0.stop();
    }
}

impl Item {
    fn new(address: Address) -> Self {
        Self {
            hosts: vec![address.host()],
            address,
            step: Step::Ask,
            stream: false,
            moves: 0,
            stopped: false,
        }
    }

    /// Where what is shown really came from, after redirects.
    pub fn origin(&self) -> &Address {
        match &self.step {
            Step::Ready(Ok(Fetched::File { origin, .. })) => origin,
            _ => &self.address,
        }
    }

    fn connect(&mut self, ctx: &egui::Context) {
        // Nothing to find out: a stream, or a name that says it is for the player.
        if self.stream || self.address.is_media() {
            self.step = Step::Ready(Ok(Fetched::Media));
            return;
        }
        let answer = Arc::new(Mutex::new(None));
        let cancel = Stop::default();
        let (address, out, stop, ctx) = (
            self.address.clone(),
            answer.clone(),
            cancel.clone(),
            ctx.clone(),
        );
        let started = std::thread::Builder::new()
            .name("web-fetch".into())
            .spawn(move || {
                let left = AtomicUsize::new(DOWNLOAD_LIMIT);
                let result = Client::new(stop)
                    .and_then(|client| client.fetch(&address, DOWNLOAD_LIMIT, &left));
                *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                crate::ui::wake::request(&ctx);
            });
        self.step = match started {
            Ok(_) => Step::Loading {
                answer,
                _stop: StopOnDrop(cancel),
            },
            Err(e) => Step::Ready(Err(format!("Could not connect: {e}"))),
        };
    }

    /// Go on to where the server leads. Another server is another question.
    fn lead(&mut self, to: Address) {
        self.step = if self.moves == REDIRECT_LIMIT {
            Step::Ready(Err(keeps_redirecting(&self.address.host())))
        } else {
            self.moves += 1;
            self.hosts = vec![to.host()];
            self.address = to;
            Step::Ask
        };
    }

    fn poll(&mut self) {
        let Step::Loading { answer, .. } = &self.step else {
            return;
        };
        let answer = answer.lock().unwrap_or_else(|e| e.into_inner()).take();
        self.step = match answer {
            None => return,
            Some(Ok(Fetched::Moved(to))) => return self.lead(to),
            Some(Ok(Fetched::MediaFrom(hosts))) => {
                self.hosts = hosts;
                self.stream = true;
                Step::Ask
            }
            Some(answer) => Step::Ready(answer),
        };
    }
}

/// A file, or an entry of a list, with the hosts it named when the user decided.
type Place = (PathBuf, Vec<String>);

/// What to do with the chosen entry of a list.
#[derive(PartialEq, Debug)]
pub enum Entry {
    Wait,
    /// It leads to these other servers.
    Ask(Vec<String>),
    Play(PathBuf),
    Failed(String),
}

/// What stands between a file and the web.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Gate {
    Open,
    /// Allowed, but not started yet.
    Press,
    Ask,
    Off,
}

#[derive(Default)]
pub struct WebState {
    pub item: Option<Item>,
    /// The chosen entry of a list, while its server is asked where it leads.
    entry: Option<(PathBuf, Item)>,
    /// What the user connected in this session.
    allowed: HashSet<Place>,
    /// What is connected now. Selecting a file never connects, even when that is allowed.
    started: Option<Place>,
    never_ask: bool,
    /// Tooltip of the toolbar's globe while what is shown comes from the web.
    pub online: Option<String>,
}

impl WebState {
    pub fn open(&mut self, address: Address) {
        self.never_ask = false;
        self.started = None;
        self.entry = None;
        self.item = Some(Item::new(address));
    }

    /// The address or the whole Inspector is closed. While it is, nothing here notices that web
    /// media is turned off, so what was started ends now.
    pub fn close(&mut self) {
        self.item = None;
        self.entry = None;
        self.started = None;
    }

    /// Move the open address along. Returns the downloaded file once there is one.
    pub fn advance(&mut self, ctx: &egui::Context, cfg: &Config) -> Option<&Path> {
        if cfg.web_access == WebAccess::Off {
            // Ends the request for an entry too, whose list the card may have replaced. What
            // was started needs a new click once web media is turned on again.
            self.entry = None;
            self.started = None;
        }
        let item = self.item.as_mut()?;
        item.stopped |= cfg.web_access == WebAccess::Off;
        item.poll();
        match (&item.step, cfg.web_access) {
            (Step::Ask, WebAccess::Allow) if !item.stopped => item.connect(ctx),
            // Turned off meanwhile: end the connection, and offer no new one after an error.
            // A finished download needs none.
            (
                Step::Loading { .. } | Step::Ready(Err(_) | Ok(Fetched::Media | Fetched::List(_))),
                WebAccess::Off,
            ) => {
                item.step = Step::Ask;
            }
            _ => {}
        }
        match &item.step {
            Step::Ready(Ok(Fetched::File { path, .. })) => Some(path),
            _ => None,
        }
    }

    pub fn connect(&mut self, ctx: &egui::Context) {
        if let Some(item) = &mut self.item {
            item.stopped = false;
            item.connect(ctx);
        }
    }

    /// Whether a file may connect to the hosts it names.
    pub fn gate(&self, path: &Path, hosts: &[String], cfg: &Config) -> Gate {
        if hosts.is_empty() {
            return Gate::Open;
        }
        let this = |place: &Place| place.0 == path && place.1 == hosts;
        match cfg.web_access {
            WebAccess::Off => Gate::Off,
            _ if self.started.as_ref().is_some_and(this) => Gate::Open,
            WebAccess::Allow => Gate::Press,
            WebAccess::Ask if self.allowed.iter().any(this) => Gate::Press,
            WebAccess::Ask => Gate::Ask,
        }
    }

    /// The user connected a file to the hosts it names.
    pub fn start(&mut self, path: &Path, hosts: &[String]) {
        let place = (path.to_path_buf(), hosts.to_vec());
        self.allowed.insert(place.clone());
        self.started = Some(place);
    }

    /// Find out where an entry of `list` leads before the player follows it there. The user
    /// allowed its own server. Nothing is left to ask when all connections are allowed.
    pub fn follow(
        &mut self,
        ctx: &egui::Context,
        cfg: &Config,
        list: &Path,
        target: &Path,
    ) -> Entry {
        if cfg.web_access != WebAccess::Ask {
            self.entry = None;
        } else if self.entry.as_ref().is_none_or(|(of, _)| of != target) {
            let address = target.to_str().and_then(Address::parse);
            self.entry = address.map(|address| {
                let mut item = Item::new(address);
                item.connect(ctx);
                (target.to_path_buf(), item)
            });
        }
        let Some((_, item)) = &mut self.entry else {
            return Entry::Play(target.to_path_buf());
        };
        item.poll();
        // Radio stations are often small lists of their own. The first address in it plays.
        let mut same = false;
        if let Step::Ready(Ok(Fetched::List(station))) = &item.step {
            let first = station
                .entries
                .iter()
                .find_map(|entry| match &entry.source {
                    Source::Web(address) => Address::parse(address),
                    _ => None,
                });
            let Some(to) = first else {
                return Entry::Failed("It is a list without anything to play.".into());
            };
            same = to.is_page() && to.same_site(&item.address);
            item.lead(to);
        }
        if matches!(item.step, Step::Ask) {
            let place = (list.to_path_buf(), item.hosts.clone());
            if !same && !self.allowed.contains(&place) {
                return Entry::Ask(place.1);
            }
            item.connect(ctx);
        }
        match &item.step {
            Step::Ask | Step::Loading { .. } => Entry::Wait,
            Step::Ready(Ok(_)) => Entry::Play(item.address.as_str().into()),
            Step::Ready(Err(error)) => Entry::Failed(error.clone()),
        }
    }

    /// The user connected the chosen entry of `list` to where it leads.
    pub fn allow_entry(&mut self, list: &Path, hosts: Vec<String>) {
        self.allowed.insert((list.to_path_buf(), hosts));
    }

    /// Another entry is chosen, or the server of this one is asked again.
    pub fn forget_entry(&mut self) {
        self.entry = None;
    }

    /// The servers of the chosen entry, once they were asked.
    pub fn entry_hosts(&self) -> Option<&[String]> {
        let (_, item) = self.entry.as_ref()?;
        (!matches!(item.step, Step::Ask | Step::Ready(Err(_)))).then_some(&item.hosts)
    }

    /// Another file is selected.
    pub fn leave(&mut self, to: &Path) {
        if self.started.as_ref().is_some_and(|(path, _)| path != to) {
            self.started = None;
            self.entry = None;
        }
    }

    /// The card shown instead of web media until the user decides.
    pub fn ask(
        &mut self,
        ui: &mut egui::Ui,
        sh: &mut Shared,
        rect: Rect,
        hosts: &[String],
        address: Option<&Address>,
        gate: Gate,
    ) -> Option<Choice> {
        let off = gate == Gate::Off;
        let place = place(hosts);
        let servers = if hosts.len() > 1 {
            "The servers"
        } else {
            "The server"
        };
        // The question may be the second one about the same address.
        let led = address.is_some() && self.item.as_ref().is_some_and(|i| i.stream || i.moves > 0);
        let from = if led {
            "The address you opened leads here."
        } else if address.is_none() && self.entry.is_some() {
            "The entry you chose leads here."
        } else {
            "This comes from the web, not from your computer."
        };
        let (title, text) = match gate {
            Gate::Off => (
                "Web media is turned off".to_owned(),
                "Change “Media from the web” in Options to open this.".to_owned(),
            ),
            Gate::Press | Gate::Open => (
                format!("Plays from {place}"),
                "Nothing is loaded from the web until you start it.".to_owned(),
            ),
            Gate::Ask => (
                format!("Connect to {place}?"),
                format!(
                    "{from} {servers} will see your IP address, and so will others it leads to."
                ),
            ),
        };
        let mut choice = None;
        let accent = sh.theme.accent;
        card(ui, sh.theme, rect, &title, &text, |ui| {
            if let Some(address) = address {
                ui.add(egui::Label::new(RichText::new(address.as_str()).small().weak()).truncate());
            }
            if !off && let Some(names) = every_server(hosts) {
                ui.label(RichText::new(names).small().color(sh.theme.text));
            }
            if gate == Gate::Ask {
                ui.checkbox(&mut self.never_ask, "Never ask again")
                    .on_hover_text(
                        "Web addresses you open connect at once from now on. Files that lead to the web still wait for you to press Play. You can change this in Options.",
                    );
                ui.add_space(4.0);
            }
            if !off {
                let play = format!("{}  Play", ph::PLAY);
                if ui
                    .add(super::dialogs::accent_button(
                        if gate == Gate::Ask { "Connect" } else { &play },
                        accent,
                        sh.theme.on_accent,
                    ))
                    .clicked()
                {
                    choice = Some(Choice::Connect);
                }
            }
            // A playlist file has nothing to cancel: selecting another file leaves it.
            if address.is_some()
                && ui
                    .add(
                        egui::Button::new(if off { "Close" } else { "Cancel" })
                            .min_size(vec2(84.0, 26.0)),
                    )
                    .clicked()
            {
                choice = Some(Choice::Close);
            }
        });
        if choice == Some(Choice::Connect) && std::mem::take(&mut self.never_ask) {
            sh.act(Action::SetWebAccess(WebAccess::Allow));
        }
        choice
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    Connect,
    Close,
}

/// "example.com", "a and b", "a and 3 others", or "a and many others".
pub fn place(hosts: &[String]) -> String {
    match hosts {
        [] => "the web".into(),
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        [first, ..] if hosts.len() > HOST_LIMIT => format!("{first} and many others"),
        [first, rest @ ..] => format!("{first} and {} others", rest.len()),
    }
}

/// Every server, for a question whose title doesn't have room for them.
fn every_server(hosts: &[String]) -> Option<String> {
    (hosts.len() > 2).then(|| {
        let more = (hosts.len() > HOST_LIMIT).then_some("and more");
        let names = hosts.iter().map(String::as_str);
        names.chain(more).collect::<Vec<_>>().join("\n")
    })
}

/// Whether a list from the web leads back to the website it is `from`. Another server, or a
/// stream or camera on the same one, is a new question.
pub fn same_site(from: &Address, target: &Path) -> bool {
    let target = target.to_str().and_then(Address::parse);
    target.is_some_and(|to| to.is_page() && to.same_site(from))
}

pub fn online_tip(hosts: &[String]) -> String {
    format!("You're connected to the web to view this\n{}", place(hosts))
}

/// Above a text whose pictures are on the web. Returns whether to load them.
pub fn pictures_bar(ui: &mut egui::Ui, t: &Theme, count: usize, hosts: &[String]) -> bool {
    let pictures = if count == 1 { "picture" } else { "pictures" };
    let text = format!("{}  {count} {pictures} from the web", ph::GLOBE);
    let mut clicked = false;
    egui::Frame::new()
        .fill(t.surface)
        .inner_margin(egui::Margin::symmetric(10, 5))
        .show(ui, |ui| {
            let row = vec2(ui.available_width(), ui.spacing().interact_size.y);
            let right = egui::Layout::right_to_left(egui::Align::Center);
            ui.allocate_ui_with_layout(row, right, |ui| {
                clicked = ui
                    .button("Load")
                    .on_hover_text("Get them from the web. The servers will see your IP address.")
                    .clicked();
                let left = egui::Layout::left_to_right(egui::Align::Center);
                ui.with_layout(left, |ui| {
                    ui.add(egui::Label::new(RichText::new(text).color(t.text)).truncate());
                });
            });
            // (egui panics at a press beside a handle that is longer than its bar, and one line is that low)
            let line = ui.text_style_height(&egui::TextStyle::Small);
            ui.spacing_mut().scroll.handle_min_length = line;
            // All of them in full: pressing the button agrees to every one.
            egui::ScrollArea::vertical()
                .id_salt("picture-servers")
                .max_height(84.0)
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    let names = RichText::new(hosts.join("\n")).small().color(t.text_dim);
                    ui.add(egui::Label::new(names).wrap());
                });
        });
    clicked
}

/// A centered globe, a title, a sentence and controls below each other.
pub fn card(
    ui: &mut egui::Ui,
    theme: &Theme,
    rect: Rect,
    title: &str,
    text: &str,
    controls: impl FnOnce(&mut egui::Ui),
) {
    let width = (rect.width() - 32.0).clamp(40.0, 340.0);
    // Centered from the height of the last frame; the first one is laid out invisibly.
    let id = ui.id().with("web-card");
    let height: Option<f32> = ui.data(|d| d.get_temp(id));
    let top = (rect.center().y - height.unwrap_or(200.0) / 2.0).max(rect.top() + 8.0);
    let area = Rect::from_min_size(
        egui::pos2(rect.center().x - width / 2.0, top),
        vec2(width, (rect.bottom() - top).max(1.0)),
    );
    let builder = egui::UiBuilder::new().id_salt("web-card").max_rect(area);
    let mut child = ui.new_child(builder);
    if height.is_none() {
        child.set_invisible();
        ui.ctx().request_repaint();
    }
    // The Inspector can be lower than the card.
    let scroll = egui::ScrollArea::vertical().auto_shrink([false, true]);
    let shown = scroll.show(&mut child, |ui| {
        ui.vertical_centered(|ui| {
            ui.spacing_mut().item_spacing.y = 8.0;
            if rect.height() > 180.0 {
                ui.label(RichText::new(ph::GLOBE).size(34.0).color(theme.accent));
            }
            ui.label(RichText::new(title).size(16.0).color(theme.text));
            ui.label(RichText::new(text).color(theme.text_dim));
            controls(ui);
        });
    });
    let used = shown.content_size.y;
    if height != Some(used) {
        ui.data_mut(|d| d.insert_temp(id, used));
        ui.ctx().request_repaint();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::playlist::{self, Origin, Playlist};

    #[test]
    fn turning_web_media_off_ends_what_is_connected() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        let mut web = WebState::default();
        web.open(Address::parse("https://example.test/live").unwrap());
        assert!(web.advance(&ctx, &cfg).is_none());
        assert!(
            matches!(web.item.as_ref().unwrap().step, Step::Ask),
            "asks first"
        );

        let cancel = Stop::default();
        web.item.as_mut().unwrap().step = Step::Loading {
            answer: Default::default(),
            _stop: StopOnDrop(cancel.clone()),
        };
        cfg.web_access = WebAccess::Off;
        web.advance(&ctx, &cfg);
        assert!(matches!(web.item.as_ref().unwrap().step, Step::Ask));
        assert!(cancel.stopped(), "the download stops");

        for answer in [Ok(Fetched::Media), Err("It did not answer".to_owned())] {
            web.item.as_mut().unwrap().step = Step::Ready(answer);
            web.advance(&ctx, &cfg);
            assert!(matches!(web.item.as_ref().unwrap().step, Step::Ask));
        }

        // The same for an entry of a list, whether the list is from the web or a file.
        let target = Path::new("https://example.test/station");
        let (file, hosts) = (Path::new("/a/radio.m3u"), ["example.test".to_owned()]);
        for from_web in [true, false] {
            if !from_web {
                web.close();
            }
            web.start(file, &hosts);
            let cancel = Stop::default();
            let mut entry = Item::new(Address::parse("https://example.test/station").unwrap());
            entry.step = Step::Loading {
                answer: Default::default(),
                _stop: StopOnDrop(cancel.clone()),
            };
            web.entry = Some((target.to_path_buf(), entry));
            cfg.web_access = WebAccess::Ask;
            web.advance(&ctx, &cfg);
            assert!(!cancel.stopped());
            assert_eq!(web.gate(file, &hosts, &cfg), Gate::Open);
            cfg.web_access = WebAccess::Off;
            web.advance(&ctx, &cfg);
            assert!(cancel.stopped(), "the request stops");
            cfg.web_access = WebAccess::Ask;
            assert_eq!(web.gate(file, &hosts, &cfg), Gate::Press, "a new click");
        }
        web.start(file, &hosts);
        web.close();
        assert_eq!(web.gate(file, &hosts, &cfg), Gate::Press, "it was hidden");

        // Even where addresses connect without a question.
        web.open(Address::parse("https://example.test/a.mp4").unwrap());
        for (access, playing) in [
            (WebAccess::Allow, true),
            (WebAccess::Off, false),
            (WebAccess::Allow, false),
        ] {
            cfg.web_access = access;
            web.advance(&ctx, &cfg);
            let step = &web.item.as_ref().unwrap().step;
            assert_eq!(matches!(step, Step::Ready(Ok(Fetched::Media))), playing);
        }
        web.connect(&ctx);
        web.advance(&ctx, &cfg);
        let item = web.item.as_ref().unwrap();
        assert!(matches!(item.step, Step::Ready(Ok(Fetched::Media))) && !item.stopped);
    }

    #[test]
    fn an_address_that_leads_elsewhere_asks_again() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        let mut web = WebState::default();
        let address = |text| Address::parse(text).unwrap();
        let answer = |web: &mut WebState, cfg: &Config, answer| {
            web.item.as_mut().unwrap().step = Step::Loading {
                answer: Arc::new(Mutex::new(Some(Ok(answer)))),
                _stop: StopOnDrop(Default::default()),
            };
            assert!(web.advance(&ctx, cfg).is_none());
        };
        web.open(address("https://a.test/live"));
        answer(&mut web, &cfg, Fetched::Moved(address("https://b.test/x")));
        let item = web.item.as_ref().unwrap();
        assert!(matches!(item.step, Step::Ask));
        assert_eq!(
            (item.address.as_str(), &*item.hosts),
            ("https://b.test/x", &["b.test".to_owned()][..])
        );

        let hosts = vec!["b.test".to_owned(), "cdn.test".to_owned()];
        answer(&mut web, &cfg, Fetched::MediaFrom(hosts.clone()));
        let item = web.item.as_ref().unwrap();
        assert!(matches!(item.step, Step::Ask) && item.hosts == hosts);
        web.connect(&ctx);
        let playing = |web: &WebState| {
            matches!(
                web.item.as_ref().unwrap().step,
                Step::Ready(Ok(Fetched::Media))
            )
        };
        assert!(playing(&web), "nothing is asked of the server again");

        // Allowed for good: no question, but no end of redirects either.
        cfg.web_access = WebAccess::Allow;
        web.open(address("https://a.test/live"));
        answer(&mut web, &cfg, Fetched::MediaFrom(hosts));
        assert!(playing(&web));
        web.open(address("https://a.test/live"));
        web.item.as_mut().unwrap().moves = REDIRECT_LIMIT;
        answer(&mut web, &cfg, Fetched::Moved(address("https://b.test/x")));
        assert!(matches!(
            web.item.as_ref().unwrap().step,
            Step::Ready(Err(_))
        ));
    }

    #[test]
    fn an_entry_that_leads_elsewhere_asks_again() {
        let ctx = egui::Context::default();
        let mut cfg = Config::default();
        let mut web = WebState::default();
        let list = Path::new("/channels.m3u8");
        let one = Path::new("https://a.test/one");
        let hosts = |names: &[&str]| -> Vec<String> { names.iter().map(|&n| n.into()).collect() };
        let answer = |web: &mut WebState, target: &Path, answer| {
            let mut item = Item::new(Address::parse(target.to_str().unwrap()).unwrap());
            item.step = Step::Loading {
                answer: Arc::new(Mutex::new(Some(answer))),
                _stop: StopOnDrop(Default::default()),
            };
            web.entry = Some((target.to_path_buf(), item));
        };
        let to = |text| Ok(Fetched::Moved(Address::parse(text).unwrap()));

        answer(&mut web, one, to("https://b.test/x"));
        let asked = Entry::Ask(hosts(&["b.test"]));
        assert_eq!(web.follow(&ctx, &cfg, list, one), asked);
        assert_eq!(web.follow(&ctx, &cfg, list, one), asked, "until answered");
        assert_eq!(web.entry_hosts(), None, "not connected there yet");

        // A stream that names other servers. One answer is enough for the whole list.
        let both = hosts(&["a.test", "cdn.test"]);
        for (target, expected) in [
            (one, Entry::Ask(both.clone())),
            (
                Path::new("https://a.test/two"),
                Entry::Play("https://a.test/two".into()),
            ),
        ] {
            answer(&mut web, target, Ok(Fetched::MediaFrom(both.clone())));
            assert_eq!(web.follow(&ctx, &cfg, list, target), expected);
            web.allow_entry(list, both.clone());
        }
        assert_eq!(web.entry_hosts(), Some(&both[..]));
        let other = Path::new("/other.m3u8");
        answer(&mut web, one, Ok(Fetched::MediaFrom(both.clone())));
        assert_eq!(web.follow(&ctx, &cfg, other, one), Entry::Ask(both));

        answer(&mut web, one, Err("It did not answer".to_owned()));
        let failed = Entry::Failed("It did not answer".into());
        assert_eq!(web.follow(&ctx, &cfg, list, one), failed);

        // A station that is a small list of its own goes on by the same rules.
        let station = |text: &str| {
            let origin = Address::parse("https://a.test/one.pls").unwrap();
            let text = format!("[playlist]\n{text}\n");
            match playlist::parse(text.as_bytes(), Origin::Web(&origin)) {
                Some(Playlist::List(list)) => Ok(Fetched::List(list)),
                _ => panic!("it should be a list"),
            }
        };
        for (text, expected) in [
            (
                "File1=/live.mp3\nFile2=/low.mp3",
                Entry::Play("https://a.test/live.mp3".into()),
            ),
            (
                "File1=http://c.test:8000/live",
                Entry::Ask(hosts(&["c.test:8000"])),
            ),
            ("File1=rtsp://a.test/live", Entry::Ask(hosts(&["a.test"]))),
        ] {
            answer(&mut web, one, station(text));
            assert_eq!(web.follow(&ctx, &cfg, list, one), expected, "{text}");
        }
        answer(&mut web, one, station("File1=/live.mp3"));
        web.entry.as_mut().unwrap().1.moves = REDIRECT_LIMIT;
        let endless = web.follow(&ctx, &cfg, list, one);
        assert!(matches!(endless, Entry::Failed(_)), "{endless:?}");

        // The player takes these itself: a name that says it is a film, and a file.
        web.forget_entry();
        for target in ["https://a.test/film.mp4", "/music/song.mp3"] {
            let play = Entry::Play(target.into());
            assert_eq!(web.follow(&ctx, &cfg, list, Path::new(target)), play);
        }
        cfg.web_access = WebAccess::Allow;
        assert_eq!(web.follow(&ctx, &cfg, list, one), Entry::Play(one.into()));
        assert!(web.entry.is_none(), "nothing to ask, so nothing is fetched");
    }

    #[test]
    fn a_press_beside_the_scroll_bar_of_servers_that_just_got_few() {
        let ctx = egui::Context::default();
        let theme = crate::ui::theme::apply(&ctx, &Default::default(), &Default::default());
        let hosts: Vec<_> = (0..50).map(|n| format!("server{n}.test")).collect();
        crate::ui::theme::press_on_a_bar_that_just_got_short(&ctx, 279.0, |ui, is_long, _| {
            let hosts = if is_long { &hosts } else { &hosts[..1] };
            pictures_bar(ui, &theme, 1, hosts);
        });
    }

    #[test]
    fn a_low_inspector_scrolls_to_the_buttons() {
        let ctx = egui::Context::default();
        let theme = Theme::filespace_dark();
        let rect = Rect::from_min_size(egui::Pos2::ZERO, vec2(400.0, 90.0));
        let button = std::cell::Cell::new(Rect::NOTHING);
        let frame = |events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(rect),
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                card(
                    ui,
                    &theme,
                    rect,
                    "Connect to a.test?",
                    &"Why. ".repeat(40),
                    |ui| {
                        button.set(ui.button("Connect").rect);
                    },
                );
            });
            output.textures_delta.clear();
        };
        for _ in 0..3 {
            frame(Vec::new());
        }
        assert!(button.get().bottom() > rect.bottom(), "it does not fit");
        frame(vec![egui::Event::PointerMoved(rect.center())]);
        for _ in 0..30 {
            frame(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta: vec2(0.0, -40.0),
                phase: egui::TouchPhase::Move,
                modifiers: Default::default(),
            }]);
        }
        assert!(button.get().bottom() <= rect.bottom(), "{:?}", button.get());
    }

    #[test]
    fn selecting_a_file_never_connects() {
        let mut cfg = Config::default();
        let mut web = WebState::default();
        let file = Path::new("/a/radio.m3u8");
        let hosts = ["cdn.test".to_owned()];
        assert_eq!(web.gate(file, &[], &cfg), Gate::Open, "a local file plays");
        assert_eq!(web.gate(file, &hosts, &cfg), Gate::Ask);
        web.start(file, &hosts);
        assert_eq!(web.gate(file, &hosts, &cfg), Gate::Open);
        let more = ["other.test".to_owned()];
        assert_eq!(web.gate(file, &more, &cfg), Gate::Ask, "it changed");
        // Coming back to it needs no new permission, but a click.
        web.leave(Path::new("/a/notes.txt"));
        assert_eq!(web.gate(file, &hosts, &cfg), Gate::Press);
        cfg.web_access = WebAccess::Allow;
        assert_eq!(web.gate(file, &more, &cfg), Gate::Press);
        web.start(file, &more);
        web.leave(file);
        assert_eq!(web.gate(file, &more, &cfg), Gate::Open);
        cfg.web_access = WebAccess::Off;
        assert_eq!(web.gate(file, &more, &cfg), Gate::Off);
    }

    #[test]
    fn a_list_from_the_web_asks_for_other_servers() {
        let list = Address::parse("https://tv.test/all.m3u").unwrap();
        for (target, same) in [
            ("https://tv.test/1.ts", true),
            ("https://www.tv.test/1.ts", true),
            ("https://cdn.test/1.ts", false),
            ("https://tv.test:8443/1.ts", false),
            ("rtsp://tv.test/1", false),
            ("/home/me/1.ts", false),
        ] {
            assert_eq!(same_site(&list, Path::new(target)), same, "{target}");
        }
    }

    #[test]
    fn hosts_are_named_briefly() {
        let hosts = |n: usize| (0..n).map(|i| format!("h{i}")).collect::<Vec<_>>();
        assert_eq!(place(&hosts(1)), "h0");
        assert_eq!(place(&hosts(2)), "h0 and h1");
        assert_eq!(place(&hosts(4)), "h0 and 3 others");
        assert_eq!(place(&hosts(HOST_LIMIT)), "h0 and 31 others");
        assert_eq!(place(&hosts(HOST_LIMIT + 1)), "h0 and many others");
    }

    #[test]
    fn a_question_names_every_server() {
        let hosts = |n: usize| (0..n).map(|i| format!("h{i}")).collect::<Vec<_>>();
        // The title does.
        assert_eq!(every_server(&hosts(2)), None);
        assert_eq!(every_server(&hosts(3)).as_deref(), Some("h0\nh1\nh2"));
        let most = every_server(&hosts(HOST_LIMIT)).unwrap();
        assert!(most.ends_with("\nh31"));
        assert_eq!(
            every_server(&hosts(HOST_LIMIT + 1)).unwrap(),
            format!("{most}\nh32\nand more")
        );
    }
}
