//! Icons of other programs: the shell is the watcher and the host of `StatusNotifierItem`, and
//! shows their menus, which are `com.canonical.dbusmenu`.
//!
//! A program gives the watcher its name on the bus, or the path of its item. From then on the item
//! is followed until its program leaves the bus: read once, and again when it says that something
//! is new. All that is here runs on one thread, which sleeps until something comes; each item is
//! a future of its own, so that one which does not answer holds up no other.
//!
//! ```text
//!   a program ──RegisterStatusNotifierItem──▶ Watcher ──▶ follow ──ItemUpdate──▶ the bar
//!                                                         ▲   │ GetAll
//!       ▲            New…, NameOwnerChanged ──────────────┘   ▼
//!       └──────────── Activate, GetLayout, Event ◀─── Order ── the bar
//! ```
//!
//! Every program of the user can do this, so what comes is held to the limits below. A path or a
//! directory that one names is not read, and a picture is scaled down before anyone sees it.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::pin;
use std::time::Duration;

use async_channel::{Receiver, Sender};
use async_io::Timer;
use futures_util::future::{Either, LocalBoxFuture, select};
use futures_util::stream::{FuturesUnordered, StreamExt as _};
use icedtea_contract::Pixels;
use icedtea_contract::system::readable;
use icedtea_ui::icons::{IconEnv, IconTheme};
use zbus::object_server::SignalEmitter;
use zbus::{Array, Connection, Dict, MessageStream, ObjectPath, OwnedVariant, Variant, interface};

use crate::bus_link::{Bus, next_pause};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const WATCHER_PATH: &str = "/StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const ITEM_PATH: &str = "/StatusNotifierItem";
const MENU: &str = "com.canonical.dbusmenu";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";
/// What the ids of all icons of Chromium begin with.
const CHROMIUM: &str = "chrome_status_icon";
/// What the name of an icon of another program begins with.
const APP: &str = "app:";

/// The most items, and those of one connection.
const MOST: usize = 64;
const MOST_OF_ONE: usize = 8;
/// The largest side of a picture that is looked at, and the side that is kept.
const LARGEST: u32 = 256;
const SIDE: u32 = 64;
/// The most pictures of one icon that are looked at.
const MOST_PICTURES: usize = 16;
/// The most characters of a text.
const TEXT: usize = 256;
/// The most entries of a menu, and the most levels.
const MOST_ENTRIES: usize = 200;
const LEVELS: usize = 4;
/// The largest answers that are looked into, in bytes: an icon in each size there is, and a menu.
const LARGEST_ITEM: usize = 8 << 20;
const LARGEST_MENU: usize = 1 << 20;
/// How long a click waits for the compositor.
const TOKEN: Duration = Duration::from_millis(500);
/// How long a program has to answer.
const ANSWER: Duration = Duration::from_secs(2);
/// What comes within this is read once.
const PAUSE: Duration = Duration::from_millis(100);
/// One that did not say what it is gets asked again so many times, after pauses that double from
/// this one on, and after that only when it says that something is new.
const TRIES: u32 = 7;
const AGAIN: Duration = Duration::from_secs(1);
/// Orders that wait for their turn. More are dropped.
const MOST_ORDERS: usize = 64;

/// What the bar is told.
#[derive(Clone, Debug, PartialEq)]
pub enum ItemUpdate {
    /// There is such an icon now, or it is another.
    Is(String, Item),
    Went(String),
    /// The menu of this one, which was asked for. Without entries it has none, or does not say.
    Menu(String, Vec<Entry>),
    /// What came of a click ([`Order::Activate`]). Without the second its program refused it: some
    /// have nothing but a menu, and don't say so before.
    Activated(String, bool),
    /// Its menu was asked for, and it did not say what is in that.
    NoMenu(String),
    /// None of them is there any more.
    Gone,
}

/// What an icon shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Item {
    /// Its tooltip and accessible name.
    pub name: String,
    /// In the icon theme, which has it; or empty.
    pub icon: String,
    pub pixels: Option<Pixels>,
    /// It is not to be shown now.
    pub is_passive: bool,
    /// A click is for its menu: it does nothing else.
    pub is_menu: bool,
    pub has_menu: bool,
}

/// A line of a menu.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entry {
    pub id: i32,
    pub label: String,
    pub is_enabled: bool,
    pub kind: EntryKind,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EntryKind {
    Plain,
    Line,
    /// It is on or off.
    Check(bool),
    /// It opens these.
    Menu(Vec<Entry>),
}

/// What the bar wants of an icon.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Order {
    /// A click, at this point of the screen.
    Activate(i32, i32),
    /// The middle button.
    Secondary(i32, i32),
    /// The wheel, by so many notches down.
    Scroll(i32),
    /// Its menu is to be shown: [`ItemUpdate::Menu`] is the answer.
    OpenMenu,
    /// This menu in it was unfolded. The answer is the same.
    Unfold(i32),
    /// This entry of it was pressed.
    Press(i32),
}

/// Gives orders. When the last one is dropped, the thread ends.
#[derive(Clone)]
pub struct Items(Sender<(String, Order)>);

impl Items {
    /// Never waits.
    pub fn order(&self, name: &str, order: Order) {
        if self.0.try_send((name.to_string(), order)).is_err() {
            tracing::debug!("an order for an icon was dropped");
        }
    }
}

/// Tell `tell` of the icons of other programs from now on, until it says that nobody listens.
///
/// # Errors
/// When there is no thread for it.
pub fn follow(
    bus: Bus,
    tell: impl Fn(ItemUpdate) -> bool + Send + 'static,
) -> std::io::Result<Items> {
    let (order, orders) = async_channel::bounded(MOST_ORDERS);
    std::thread::Builder::new()
        .name("tray-items".into())
        .spawn(move || icedtea_bus::block_on(run(&bus, &orders, &tell)))?;
    Ok(Items(order))
}

/// Connect, and again when that is lost.
async fn run(bus: &Bus, orders: &Receiver<(String, Order)>, tell: &dyn Fn(ItemUpdate) -> bool) {
    let mut pause = Duration::ZERO;
    loop {
        match host(bus, orders, tell).await {
            Ok(()) => return,
            Err(err) => tracing::warn!(%err, "no icons of other programs"),
        }
        if !tell(ItemUpdate::Gone) {
            return;
        }
        pause = next_pause(pause);
        Timer::after(pause).await;
    }
}

/// What `work` comes to, if it does so in time.
async fn within<T>(limit: Duration, work: impl Future<Output = T>) -> Option<T> {
    match select(pin!(work), pin!(Timer::after(limit))).await {
        Either::Left((done, _)) => Some(done),
        Either::Right(_) => None,
    }
}

/// Where an item is on the bus.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Address {
    owner: String,
    path: String,
}

impl Address {
    /// As the watcher tells other hosts of it.
    fn text(&self) -> String {
        format!("{}{}", self.owner, self.path)
    }
}

/// The watcher's object. It only passes on who came.
struct Watcher {
    came: Sender<(String, String)>,
    items: Vec<String>,
}

#[interface(name = "org.kde.StatusNotifierWatcher")]
impl Watcher {
    async fn register_status_notifier_item(
        &self,
        service: &str,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) {
        let Some(sender) = header.sender() else {
            return;
        };
        // More than there is room for are none.
        let _ = self
            .came
            .try_send((sender.to_string(), service.to_string()));
    }

    /// There is one host, which is this.
    async fn register_status_notifier_host(&self, _service: &str) {}

    #[zbus(property)]
    fn registered_status_notifier_items(&self) -> Vec<String> {
        self.items.clone()
    }

    #[zbus(property)]
    fn is_status_notifier_host_registered(&self) -> bool {
        true
    }

    #[zbus(property)]
    fn protocol_version(&self) -> i32 {
        0
    }

    #[zbus(signal)]
    async fn status_notifier_item_registered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_item_unregistered(
        emitter: &SignalEmitter<'_>,
        service: &str,
    ) -> zbus::Result<()>;

    #[zbus(signal)]
    async fn status_notifier_host_registered(emitter: &SignalEmitter<'_>) -> zbus::Result<()>;
}

/// An item that is followed.
struct Followed {
    address: Address,
    /// Its icon's, from the first answer on.
    name: Option<String>,
    menu: Option<String>,
    process: u32,
    /// What was told of it.
    told: Option<Item>,
}

/// What the futures of the host come to.
enum Event {
    /// The state of the item with this number, and what is to go on from there.
    Read(u64, Box<Following>, Option<Read>),
    Ended(u64),
    /// An order is done. What is to be told of it.
    Done(Option<ItemUpdate>),
}

/// The items that there are, and all that is under way.
struct Host<'a> {
    conn: Connection,
    items: BTreeMap<u64, Followed>,
    next: u64,
    /// To see whether it has an icon by the name that an item says. There from the first one on.
    theme: Option<IconTheme>,
    /// The connections that had too many, which was said once for each.
    refused: BTreeSet<String>,
    tell: &'a dyn Fn(ItemUpdate) -> bool,
}

/// Have the watcher's name, once whoever has it now has let go of it. It is then ours until we
/// leave. Without it nobody gives orders any more.
async fn own_name(conn: &Connection, orders: &Receiver<(String, Order)>) -> zbus::Result<bool> {
    let bus = zbus::fdo::DBusProxy::new(conn).await?;
    let mut acquired = bus.receive_name_acquired().await?;
    // The bus has us wait for our turn.
    let flags = zbus::fdo::RequestNameFlags::empty();
    let reply = conn.request_name_with_flags(WATCHER, flags).await?;
    if reply != zbus::fdo::RequestNameReply::InQueue {
        return Ok(true);
    }
    tracing::warn!("another program shows the icons of other programs");
    let mut lost = pin!(conn.closed());
    loop {
        let (name, order) = (pin!(acquired.next()), pin!(orders.recv()));
        match select(select(name, order), &mut lost).await {
            Either::Left((Either::Left((Some(name), _)), _)) => {
                if name.args().is_ok_and(|args| args.name == WATCHER) {
                    return Ok(true);
                }
            }
            // There is no icon that it could be for.
            Either::Left((Either::Right((Ok(_), _)), _)) => {}
            Either::Left((Either::Right((Err(_), _)), _)) => return Ok(false),
            Either::Left((Either::Left((None, _)), _)) | Either::Right(_) => {
                return Err(zbus::Error::Failure("the connection ended".into()));
            }
        }
    }
}

async fn host(
    bus: &Bus,
    orders: &Receiver<(String, Order)>,
    tell: &dyn Fn(ItemUpdate) -> bool,
) -> zbus::Result<()> {
    let builder = match bus {
        Bus::Session => zbus::connection::Builder::session(),
        Bus::At(address) => zbus::connection::Builder::address(address.as_str()),
    };
    let (came, coming) = async_channel::bounded(MOST);
    let watcher = Watcher {
        came,
        items: Vec::new(),
    };
    let builder = builder.serve_at(WATCHER_PATH, watcher);
    let conn = icedtea_bus::build(builder.method_timeout(ANSWER)).await?;
    if !own_name(&conn, orders).await? {
        return Ok(());
    }
    let emitter = SignalEmitter::new(&conn, WATCHER_PATH)?;
    Watcher::status_notifier_host_registered(&emitter).await?;
    let mut host = Host {
        conn: conn.clone(),
        items: BTreeMap::new(),
        next: 0,
        theme: None,
        refused: BTreeSet::new(),
        tell,
    };
    let mut work: FuturesUnordered<LocalBoxFuture<'_, Event>> = FuturesUnordered::new();
    let mut lost = pin!(conn.closed());
    loop {
        enum Next {
            Came((String, String)),
            Ordered((String, Order)),
            Event(Event),
            /// Nobody gives orders any more.
            Over,
            Lost,
        }
        let next = {
            let came = pin!(coming.recv());
            let ordered = pin!(orders.recv());
            let event = pin!(async {
                match work.next().await {
                    Some(event) => event,
                    None => std::future::pending().await,
                }
            });
            let first = select(came, select(ordered, event));
            match select(first, &mut lost).await {
                Either::Left((Either::Left((came, _)), _)) => came.map_or(Next::Lost, Next::Came),
                Either::Left((Either::Right((Either::Left((order, _)), _)), _)) => {
                    order.map_or(Next::Over, Next::Ordered)
                }
                Either::Left((Either::Right((Either::Right((event, _)), _)), _)) => {
                    Next::Event(event)
                }
                Either::Right(_) => Next::Lost,
            }
        };
        match next {
            Next::Came((sender, service)) => {
                if let Some((number, begin)) = host.came(&sender, &service) {
                    work.push(Box::pin(begin_following(number, conn.clone(), begin)));
                }
            }
            Next::Ordered((name, order)) => {
                if let Some(item) = host.named(&name) {
                    let doing = carry_out(
                        conn.clone(),
                        name,
                        item.address.clone(),
                        item.menu.clone(),
                        item.process,
                        order,
                    );
                    work.push(Box::pin(doing));
                }
            }
            Next::Event(Event::Read(number, following, read)) => {
                if let Some(read) = read
                    && !host.is(number, read).await?
                {
                    return Ok(());
                }
                if host.items.contains_key(&number) {
                    work.push(Box::pin(go_on(number, following)));
                }
            }
            Next::Event(Event::Ended(number)) => {
                if !host.went(number).await? {
                    return Ok(());
                }
            }
            Next::Event(Event::Done(update)) => {
                if update.is_some_and(|update| !tell(update)) {
                    return Ok(());
                }
            }
            Next::Over => return Ok(()),
            Next::Lost => return Err(zbus::Error::Failure("the connection ended".into())),
        }
    }
}

impl Host<'_> {
    /// Somebody has an item. Its number and what it said, if there is room.
    fn came(&mut self, sender: &str, service: &str) -> Option<(u64, Begin)> {
        let begin = begin(sender, service)?;
        let of_one = |it: &&Followed| it.address.owner == sender;
        if self.items.len() >= MOST || self.items.values().filter(of_one).count() >= MOST_OF_ONE {
            // Said once for each, and not for all that ever come.
            if self.refused.len() < MOST && self.refused.insert(sender.to_string()) {
                tracing::warn!("there are too many icons of other programs");
            }
            return None;
        }
        let address = Address {
            owner: sender.to_string(),
            path: begin.path.clone(),
        };
        // It says so again after each restart of a watcher, and some do for no reason.
        if self.items.values().any(|it| it.address == address) {
            return None;
        }
        self.next += 1;
        let item = Followed {
            address,
            name: None,
            menu: None,
            process: 0,
            told: None,
        };
        self.items.insert(self.next, item);
        Some((self.next, begin))
    }

    fn named(&self, name: &str) -> Option<&Followed> {
        let mut items = self.items.values();
        items.find(|it| it.name.as_deref() == Some(name))
    }

    /// The item has been read. Whether somebody listens.
    async fn is(&mut self, number: u64, mut read: Read) -> zbus::Result<bool> {
        if !self.has_icon(&read.item.icon) {
            read.item.icon = String::new();
        }
        let Some(item) = self.items.get(&number) else {
            return Ok(true);
        };
        let is_new = item.name.is_none();
        // One that gave its path, and its program's name as well, is one.
        let is_same = |(other, it): (&u64, &Followed)| {
            *other != number
                && it.address.owner == read.owner
                && it.address.path == item.address.path
        };
        if is_new && self.items.iter().any(is_same) {
            self.items.remove(&number);
            return Ok(true);
        }
        let name = match &item.name {
            // It keeps its place, whatever it says later.
            Some(name) => name.clone(),
            None => self.free_name(&read.id),
        };
        let Some(item) = self.items.get_mut(&number) else {
            return Ok(true);
        };
        (item.name, item.menu) = (Some(name.clone()), read.menu);
        item.process = read.process;
        if is_new {
            item.address.owner = read.owner;
            let text = item.address.text();
            self.publish().await?;
            let emitter = SignalEmitter::new(&self.conn, WATCHER_PATH)?;
            Watcher::status_notifier_item_registered(&emitter, &text).await?;
        }
        let Some(item) = self.items.get_mut(&number) else {
            return Ok(true);
        };
        if item.told.as_ref() == Some(&read.item) {
            return Ok(true);
        }
        item.told = Some(read.item.clone());
        Ok((self.tell)(ItemUpdate::Is(name, read.item)))
    }

    fn has_icon(&mut self, name: &str) -> bool {
        if name.is_empty() {
            return false;
        }
        let env = IconEnv::from_env();
        if self
            .theme
            .as_ref()
            .is_none_or(|it| it.name() != env.theme_name())
        {
            self.theme = Some(IconTheme::from_icon_env(&env));
        }
        // It has something else for one that it does not know.
        let file = self
            .theme
            .as_mut()
            .and_then(|it| it.lookup(name, 16, 1, false));
        file.is_some_and(|file| file.path.file_stem().is_some_and(|stem| stem == name))
    }

    /// The name of an icon with that id: another one with the same is the second.
    fn free_name(&self, id: &str) -> String {
        let longest = icedtea_registry_schema::tray::LONGEST - APP.len() - 4;
        let id = &id[..id.floor_char_boundary(longest)];
        let first = format!("{APP}{id}");
        let others = (2..).map(|count| format!("{first} {count}"));
        let mut names = std::iter::once(first.clone()).chain(others);
        let free = names.find(|name| self.named(name).is_none());
        free.unwrap_or_else(|| first.clone())
    }

    async fn went(&mut self, number: u64) -> zbus::Result<bool> {
        let Some(item) = self.items.remove(&number) else {
            return Ok(true);
        };
        let Some(name) = item.name else {
            return Ok(true);
        };
        self.publish().await?;
        let emitter = SignalEmitter::new(&self.conn, WATCHER_PATH)?;
        let text = item.address.text();
        Watcher::status_notifier_item_unregistered(&emitter, &text).await?;
        Ok((self.tell)(ItemUpdate::Went(name)))
    }

    /// Have the watcher's property be the items there are.
    async fn publish(&self) -> zbus::Result<()> {
        let known = self.items.values().filter(|it| it.name.is_some());
        let items = known.map(|it| it.address.text()).collect();
        let server = self.conn.object_server();
        let watcher = server.interface::<_, Watcher>(WATCHER_PATH).await?;
        let mut object = watcher.get_mut().await;
        object.items = items;
        let emitter = watcher.signal_emitter();
        object
            .registered_status_notifier_items_changed(emitter)
            .await
    }
}

/// What a program said when it came.
struct Begin {
    /// Whom to ask for the item: a name on the bus.
    name: String,
    path: String,
}

/// `service` is a name on the bus, or a path of the sender's.
fn begin(sender: &str, service: &str) -> Option<Begin> {
    if service.starts_with('/') {
        ObjectPath::try_from(service).ok()?;
        return Some(Begin {
            name: sender.to_string(),
            path: service.to_string(),
        });
    }
    zbus::names::BusName::try_from(service).ok()?;
    Some(Begin {
        name: service.to_string(),
        path: ITEM_PATH.to_string(),
    })
}

/// An item, and the signals that tell of its news.
struct Following {
    conn: Connection,
    address: Address,
    news: MessageStream,
    ends: MessageStream,
    /// Its process, or 0 if the bus does not say, and the file name of that one's program.
    process: u32,
    program: String,
    /// How many times in a row it did not say what it is.
    failed: u32,
}

/// What an item said.
struct Read {
    owner: String,
    process: u32,
    id: String,
    menu: Option<String>,
    item: Item,
}

async fn begin_following(number: u64, conn: Connection, begin: Begin) -> Event {
    let started = within(ANSWER * 2, subscribe(conn, begin)).await;
    match started {
        Some(Ok(mut following)) => {
            let (read, _) = following.read().await;
            Event::Read(number, Box::new(following), read)
        }
        Some(Err(err)) => {
            tracing::debug!(%err, "an icon of another program is not followed");
            Event::Ended(number)
        }
        None => Event::Ended(number),
    }
}

/// Listen first, and see then who is there: so nothing is missed.
async fn subscribe(conn: Connection, begin: Begin) -> zbus::Result<Following> {
    let bus = zbus::fdo::DBusProxy::new(&conn).await?;
    let owner = bus.get_name_owner(begin.name.as_str().try_into()?).await?;
    let owner = owner.to_string();
    let signals = || zbus::MatchRule::builder().msg_type(zbus::message::Type::Signal);
    let news = signals()
        .sender(owner.clone())
        .path(begin.path.clone())
        .interface(ITEM)
        .build()?;
    let ends = signals()
        .sender("org.freedesktop.DBus")
        .interface("org.freedesktop.DBus")
        .member("NameOwnerChanged")
        .arg(0, owner.clone())
        .build()?;
    // More news than one says nothing new.
    let news = MessageStream::for_match_rule(news, &conn, NonZeroUsize::new(8)).await?;
    let ends = MessageStream::for_match_rule(ends, &conn, NonZeroUsize::new(2)).await?;
    // It may have gone before that was heard.
    bus.get_name_owner(owner.as_str().try_into()?).await?;
    let process = bus.get_connection_unix_process_id(owner.as_str().try_into()?);
    let process = process.await.unwrap_or(0);
    let program = program_of(process);
    let path = begin.path;
    let address = Address { owner, path };
    Ok(Following {
        conn,
        address,
        news,
        ends,
        process,
        program,
        failed: 0,
    })
}

/// The file name of the program that this process runs. It is not known of every one.
fn program_of(process: u32) -> String {
    let file = std::fs::read_link(format!("/proc/{process}/exe")).unwrap_or_default();
    let name = file.file_name().unwrap_or_default().to_string_lossy();
    // It was updated since.
    one_line(name.strip_suffix(" (deleted)").unwrap_or(&name))
}

impl Following {
    /// What it says that it is, and whether it had news meanwhile.
    async fn read(&mut self) -> (Option<Read>, bool) {
        let reading = read(&self.conn, &self.address, &self.program);
        let (mut read, has_news) = while_heard(&mut self.news, reading).await;
        if let Some(read) = &mut read {
            read.process = self.process;
        }
        self.failed = match read {
            Some(_) => 0,
            None => self.failed.saturating_add(1),
        };
        (read, has_news)
    }
}

/// Until one that failed so many times is asked again.
fn pause(failed: u32) -> Option<Duration> {
    let doubled = failed.checked_sub(1).filter(|before| *before < TRIES)?;
    Some(AGAIN * 2u32.pow(doubled))
}

/// Wait for news of the item, or until it is asked again, and read it.
async fn go_on(number: u64, mut following: Box<Following>) -> Event {
    let is_news = {
        let news = pin!(following.news.next());
        let ends = pin!(following.ends.next());
        let again = pin!(async {
            match pause(following.failed) {
                Some(pause) => drop(Timer::after(pause).await),
                None => std::future::pending().await,
            }
        });
        match select(select(news, again), ends).await {
            Either::Left((Either::Left((news, _)), _)) => news.is_some(),
            Either::Left((Either::Right(_), _)) => true,
            Either::Right(_) => false,
        }
    };
    if !is_news {
        return Event::Ended(number);
    }
    // What comes with it is read with it.
    let news = &mut following.news;
    let (_, _) = while_heard(news, Timer::after(PAUSE)).await;
    let mut read = None;
    // What came while it was read may be missing. Once more, and then it has to wait its turn.
    for _ in 0..2 {
        let (done, is_old) = following.read().await;
        read = done;
        if !is_old {
            break;
        }
        while_heard(&mut following.news, Timer::after(PAUSE)).await;
    }
    Event::Read(number, following, read)
}

/// Do `work`, and hear what the item says meanwhile: nobody else on the connection is answered
/// while what one says is left lying. The second is whether it said something.
async fn while_heard<T>(news: &mut MessageStream, work: impl Future<Output = T>) -> (T, bool) {
    let mut work = pin!(work);
    let mut has_news = false;
    loop {
        match select(work.as_mut(), news.next()).await {
            Either::Left((done, _)) => return (done, has_news),
            Either::Right((Some(_), _)) => has_news = true,
            Either::Right((None, _)) => return (work.await, has_news),
        }
    }
}

type Properties = HashMap<String, OwnedVariant>;

async fn read(conn: &Connection, address: &Address, program: &str) -> Option<Read> {
    let owner = address.owner.as_str();
    let object = Object(conn, owner, &address.path, PROPERTIES);
    let answer = object.call("GetAll", &(ITEM,)).await?;
    if answer.body().len() > LARGEST_ITEM {
        return None;
    }
    let properties: Properties = answer.body().deserialize().ok()?;
    let mut read = item(&properties, &address.owner);
    // Chromium, and so each program made with it, counts these up from its start on.
    if read.id.starts_with(CHROMIUM) {
        read.id = format!("{CHROMIUM} {program}");
    }
    Some(read)
}

/// The item that these are the properties of.
fn item(properties: &Properties, owner: &str) -> Read {
    let text = |name: &str| match properties.get(name).map(|value| &**value) {
        Some(Variant::Str(text)) => one_line(text),
        _ => String::new(),
    };
    let is_urgent = text("Status") == "NeedsAttention";
    let pick = |name: &str| {
        let urgent = is_urgent.then(|| text(&format!("Attention{name}")));
        let urgent = urgent.filter(|text| !text.is_empty());
        urgent.unwrap_or_else(|| text(name))
    };
    let icon = pick("IconName");
    let picture = |name: &str| picture(properties.get(name)?);
    let pixels = is_urgent
        .then(|| picture("AttentionIconPixmap"))
        .flatten()
        .or_else(|| picture("IconPixmap"));
    let id = text("Id");
    let id = if id.is_empty() {
        "unnamed".to_string()
    } else {
        id
    };
    let title = text("Title");
    let tooltip = match properties.get("ToolTip").map(|value| &**value) {
        Some(Variant::Structure(tip)) => match tip.fields().get(2) {
            Some(Variant::Str(text)) => one_line(text),
            _ => String::new(),
        },
        _ => String::new(),
    };
    let names = [tooltip, title, id.clone()];
    let name = names.into_iter().find(|name| !name.is_empty());
    let menu = match properties.get("Menu").map(|value| &**value) {
        // Some have this for none.
        Some(Variant::ObjectPath(path)) if !matches!(path.as_str(), "/" | "/NO_DBUSMENU") => {
            Some(path.to_string())
        }
        _ => None,
    };
    let is_menu = matches!(
        properties.get("ItemIsMenu").map(|value| &**value),
        Some(Variant::Bool(true))
    );
    Read {
        owner: owner.to_string(),
        process: 0,
        id,
        item: Item {
            name: name.unwrap_or_default(),
            // A path is not read.
            icon: if icon.contains('/') {
                String::new()
            } else {
                icon
            },
            pixels,
            is_passive: text("Status") == "Passive",
            is_menu,
            has_menu: menu.is_some(),
        },
        menu,
    }
}

fn one_line(text: &str) -> String {
    let start = &text[..text.floor_char_boundary(TEXT * 4)];
    readable(start).chars().take(TEXT).collect()
}

/// The best of the pictures in an `a(iiay)`: the smallest that is large enough, or the largest.
/// They are ARGB, the highest byte first.
fn picture(value: &Variant<'_>) -> Option<Pixels> {
    let Variant::Array(all) = value else {
        return None;
    };
    let mut best: Option<(u32, u32, &Array<'_>)> = None;
    for one in all.inner().iter().take(MOST_PICTURES) {
        let Variant::Structure(one) = one else {
            continue;
        };
        let [
            Variant::I32(width),
            Variant::I32(height),
            Variant::Array(bytes),
        ] = one.fields()
        else {
            continue;
        };
        let (Ok(width), Ok(height)) = (u32::try_from(*width), u32::try_from(*height)) else {
            continue;
        };
        let is_fine = (1..=LARGEST).contains(&width) && (1..=LARGEST).contains(&height);
        if !is_fine || bytes.len() != (width * height * 4) as usize {
            continue;
        }
        let is_better = best.is_none_or(|(had, _, _)| {
            if had < SIDE {
                width > had
            } else {
                (SIDE..had).contains(&width)
            }
        });
        if is_better {
            best = Some((width, height, bytes));
        }
    }
    let (width, height, bytes) = best?;
    let argb = Vec::<u8>::try_from(bytes.try_clone().ok()?).ok()?;
    let rgba = argb
        .as_chunks::<4>()
        .0
        .iter()
        .flat_map(|p| [p[1], p[2], p[3], p[0]]);
    Pixels::new(width, height, rgba.collect())?.fit(SIDE)
}

/// The user has clicked the icon of this process. Let the compositor know, which gives it the
/// keyboard once if it asks for that, and give it the token to ask with.
async fn may_come_to_front(conn: &Connection, address: &Address, process: u32) {
    use icedtea_contract::{COMPOSITOR_BUS_NAME, COMPOSITOR_IFACE, COMPOSITOR_PATH};
    let (name, path, iface) = (COMPOSITOR_BUS_NAME, COMPOSITOR_PATH, COMPOSITOR_IFACE);
    if process == 0 {
        return;
    }
    let of = &(process,);
    let told = conn.call_method(Some(name), path, Some(iface), "TrayActivated", of);
    if told.await.is_err() {
        return;
    }
    let (done, token) = async_channel::bounded(1);
    let ask = move || drop(done.try_send(crate::activation::token()));
    let asked = std::thread::Builder::new().name("tray-token".into());
    let Some(token) = asked.spawn(ask).ok().map(|_| token) else {
        return;
    };
    let Ok(Some(token)) = token.recv().await else {
        return;
    };
    // Few know this one, and none has to answer it.
    let call = zbus::Message::method_call(address.path.as_str(), "ProvideXdgActivationToken")
        .destination(address.owner.as_str())
        .interface(ITEM)
        .with_flags(zbus::message::Flags::NO_REPLY_EXPECTED)
        .build(&(token,));
    if let Ok(call) = call {
        let _ = conn.send(&call).await;
    }
}

/// Do what the bar wants of an item.
async fn carry_out(
    conn: Connection,
    name: String,
    address: Address,
    menu: Option<String>,
    process: u32,
    order: Order,
) -> Event {
    if matches!(order, Order::Activate(..) | Order::Press(_)) {
        let _ = within(TOKEN, may_come_to_front(&conn, &address, process)).await;
    }
    let owner = address.owner.as_str();
    let item = Object(&conn, owner, &address.path, ITEM);
    let menu = menu.as_deref().map(|path| Object(&conn, owner, path, MENU));
    let unfolded = match order {
        Order::Unfold(id) => id,
        _ => 0,
    };
    match (order, menu) {
        (Order::Activate(x, y), _) => {
            let is_refused = item.refuses("Activate", &(x, y)).await;
            return Event::Done(Some(ItemUpdate::Activated(name, !is_refused)));
        }
        (Order::Secondary(x, y), _) => item.have("SecondaryActivate", &(x, y)).await,
        (Order::Scroll(by), _) => item.have("Scroll", &(by, "vertical")).await,
        (Order::OpenMenu | Order::Unfold(_), menu) => {
            let entries = match menu {
                Some(menu) => within(ANSWER * 2, read_menu(&menu, unfolded))
                    .await
                    .flatten(),
                // It has none, and so nothing in it.
                None => Some(Vec::new()),
            };
            return Event::Done(match entries {
                Some(entries) => Some(ItemUpdate::Menu(name, entries)),
                None if unfolded == 0 => Some(ItemUpdate::NoMenu(name)),
                // What is known of it stays.
                None => None,
            });
        }
        (Order::Press(id), Some(menu)) => {
            let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
            let now = now.map_or(0, |now| now.as_secs() as u32);
            menu.have("Event", &(id, "clicked", Variant::I32(0), now))
                .await;
        }
        (Order::Press(_), None) => {}
    }
    Event::Done(None)
}

/// An object of a program, with one of its interfaces.
struct Object<'a>(&'a Connection, &'a str, &'a str, &'static str);

impl Object<'_> {
    async fn ask<A>(&self, member: &str, args: &A) -> Option<zbus::Result<zbus::Message>>
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let Object(conn, owner, path, iface) = self;
        let answer = conn.call_method(Some(*owner), *path, Some(*iface), member, args);
        within(ANSWER, answer).await
    }

    async fn call<A>(&self, member: &str, args: &A) -> Option<zbus::Message>
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
    {
        self.ask(member, args).await?.ok()
    }

    /// Whether it answers that it can't. One that says nothing may be doing it.
    async fn refuses<A>(&self, member: &str, args: &A) -> bool
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let answer = self.ask(member, args).await;
        matches!(answer, Some(Err(err)) if icedtea_bus::answered(&err).is_some())
    }

    /// Have it do something. It is no matter if it can't.
    async fn have<A>(&self, member: &str, args: &A)
    where
        A: serde::Serialize + zbus::zvariant::DynamicType,
    {
        let _ = self.call(member, args).await;
    }
}

/// The whole menu, as this menu in it is unfolded: the menu itself is 0.
async fn read_menu(menu: &Object<'_>, unfolded: i32) -> Option<Vec<Entry>> {
    // Some only make it now.
    menu.have("AboutToShow", &(unfolded,)).await;
    let wanted = [
        "type",
        "label",
        "enabled",
        "visible",
        "toggle-type",
        "toggle-state",
        "children-display",
    ];
    let args = (0i32, LEVELS as i32, &wanted[..]);
    let answer = menu.call("GetLayout", &args).await?;
    let body = answer.body();
    if body.len() > LARGEST_MENU {
        return None;
    }
    let (_, root): (u32, Node<'_>) = body.deserialize().ok()?;
    let mut left = MOST_ENTRIES;
    Some(entries(&root.2, LEVELS, &mut left))
}

/// An entry as it comes: its number, what is said of it, and those below it.
type Node<'a> = (i32, HashMap<String, Variant<'a>>, Vec<Variant<'a>>);

/// The entries that these are, down to so many levels, and no more than are `left`.
fn entries(children: &[Variant<'_>], levels: usize, left: &mut usize) -> Vec<Entry> {
    let mut entries = Vec::new();
    for child in children {
        if *left == 0 {
            break;
        }
        if let Some(entry) = entry(child, levels, left) {
            entries.push(entry);
        }
    }
    entries
}

/// What is in a variant, and in one in that.
fn inside<'a>(mut value: &'a Variant<'a>) -> &'a Variant<'a> {
    while let Variant::Variant(inner) = value {
        value = inner;
    }
    value
}

fn property<'a>(properties: &'a Dict<'a, 'a>, name: &str) -> Option<&'a Variant<'a>> {
    let mut all = properties.iter();
    let is_it = |key: &Variant<'_>| matches!(key, Variant::Str(key) if key.as_str() == name);
    all.find_map(|(key, value)| is_it(key).then(|| inside(value)))
}

fn entry(value: &Variant<'_>, levels: usize, left: &mut usize) -> Option<Entry> {
    let Variant::Structure(entry) = inside(value) else {
        return None;
    };
    let [
        Variant::I32(id),
        Variant::Dict(properties),
        Variant::Array(children),
    ] = entry.fields()
    else {
        return None;
    };
    let get = |name: &str| property(properties, name);
    let text = |name: &str| match get(name) {
        Some(Variant::Str(text)) => one_line(text),
        _ => String::new(),
    };
    let is_off = |name: &str| matches!(get(name), Some(Variant::Bool(false)));
    *left -= 1;
    if is_off("visible") {
        return None;
    }
    let is_toggle = !text("toggle-type").is_empty();
    let kind = if text("type") == "separator" {
        EntryKind::Line
    } else if text("children-display") == "submenu" {
        let below = if levels > 1 {
            entries(children.inner(), levels - 1, left)
        } else {
            Vec::new()
        };
        EntryKind::Menu(below)
    } else if is_toggle {
        EntryKind::Check(matches!(get("toggle-state"), Some(Variant::I32(1))))
    } else {
        EntryKind::Plain
    };
    Some(Entry {
        id: *id,
        label: without_mnemonic(&text("label")),
        is_enabled: !is_off("enabled"),
        kind,
    })
}

/// `_File` as `File`: the letter after a single `_` is for the keyboard. Two are one.
fn without_mnemonic(label: &str) -> String {
    let mut text = String::with_capacity(label.len());
    let mut chars = label.chars();
    while let Some(c) = chars.next() {
        if c == '_' {
            text.extend(chars.next());
        } else {
            text.push(c);
        }
    }
    text
}
