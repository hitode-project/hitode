use super::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};

/// What a test server saw: method, path and whether credentials came along.
type Seen = Arc<Mutex<Vec<(String, String, bool)>>>;

struct Server {
    address: String,
    seen: Seen,
}

fn serve(
    answer: impl Fn(&str, &str, Option<(usize, usize)>, &mut TcpStream) + Send + 'static,
) -> Server {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = format!("http://{}/dav", listener.local_addr().unwrap());
    let seen = Seen::default();
    let log = seen.clone();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = stream.unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut request = String::new();
            reader.read_line(&mut request).unwrap();
            let mut parts = request.split(' ');
            let (Some(method), Some(path)) = (parts.next(), parts.next()) else {
                continue;
            };
            let (mut length, mut range, mut account) = (0, None, false);
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let Some((name, value)) = line.trim().split_once(':') else {
                    break;
                };
                let value = value.trim();
                match name.to_ascii_lowercase().as_str() {
                    "content-length" => length = value.parse().unwrap(),
                    "authorization" => account = true,
                    "range" => {
                        let (from, to) = value["bytes=".len()..].split_once('-').unwrap();
                        range = Some((from.parse().unwrap(), to.parse().unwrap()));
                    }
                    _ => {}
                }
            }
            io::copy(&mut reader.take(length), &mut io::sink()).unwrap();
            log.lock()
                .unwrap()
                .push((method.into(), path.into(), account));
            answer(method, path, range, &mut stream);
        }
    });
    Server { address, seen }
}

fn reply(stream: &mut TcpStream, status: &str, headers: &str, body: &[u8]) {
    let head = format!(
        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n{headers}\r\n",
        body.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(body);
}

fn part(stream: &mut TcpStream, data: &[u8], (from, to): (usize, usize)) {
    let range = format!("Content-Range: bytes {from}-{to}/{}\r\n", data.len());
    reply(stream, "206 Partial Content", &range, &data[from..=to]);
}

fn version(size: u64, tag: &str) -> Version {
    Version {
        size,
        modified: 0,
        tag: tag.into(),
    }
}

// spec: HOST-NET-5
#[test]
fn webdav_lists_direct_children_with_their_versions() {
    let listing = r#"<?xml version="1.0"?>
<D:multistatus xmlns:D="DAV:">
<D:response><D:href>/dav/%E3%82%B2/</D:href><D:propstat><D:prop>
 <D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
<D:response><D:href>http://nas.example/dav/%E3%82%B2/a%20&amp;%20b.xp3</D:href><D:propstat><D:prop>
 <D:resourcetype/><D:getcontentlength>4294967297</D:getcontentlength>
 <D:getlastmodified>Tue, 01 Dec 2026 00:00:10 GMT</D:getlastmodified>
 <D:getetag>&quot;v&#49;&quot;</D:getetag></D:prop></D:propstat></D:response>
<D:response><D:href>/dav/%E3%82%B2/save/</D:href><D:propstat><D:prop>
 <D:resourcetype><D:collection/></D:resourcetype></D:prop></D:propstat></D:response>
<D:response><D:href>/dav/%E3%82%B2/save/deep.dat</D:href></D:response>
<D:response><D:href>/dav/%E3%82%B2/..%2Fout</D:href></D:response>
</D:multistatus>"#;
    let server = serve(move |method, _, _, stream| {
        assert_eq!(method, "PROPFIND");
        let host = format!("http://{}/", stream.local_addr().unwrap());
        let body = listing.replace("http://nas.example/", &host);
        reply(stream, "207 Multi-Status", "", body.as_bytes());
    });
    let dav = webdav::WebDav::new(&server.address, "me", "secret", true).unwrap();
    let children = dav.list("ゲ").unwrap();
    let expected = [
        Listed {
            name: "a & b.xp3".into(),
            directory: false,
            version: Version {
                size: 4_294_967_297,
                modified: 1_796_083_210,
                tag: "\"v1\"".into(),
            },
            unsized_file: false,
        },
        Listed {
            name: "save".into(),
            directory: true,
            version: Version::default(),
            unsized_file: false,
        },
    ];
    assert_eq!(children, expected);
    let seen = server.seen.lock().unwrap();
    assert_eq!(*seen, [("PROPFIND".into(), "/dav/%E3%82%B2/".into(), true)]);
}

// spec: HOST-NET-5
#[test]
fn webdav_reads_ranges_and_keeps_the_password_from_other_servers() {
    let data: Vec<u8> = (0..=255).cycle().take(5000).collect();
    let bytes = data.clone();
    let storage = serve(move |_, _, range, stream| part(stream, &bytes, range.unwrap()));
    let target = storage.address.clone();
    let server = serve(move |_, _, _, stream| {
        reply(
            stream,
            "302 Found",
            &format!("Location: {target}/signed\r\n"),
            b"",
        );
    });
    let dav = webdav::WebDav::new(&server.address, "me", "secret", true).unwrap();
    let mut read = vec![0; 1000];
    dav.read("a.xp3", &version(5000, "\"v1\""), 3000, &mut read)
        .unwrap();
    assert_eq!(read, data[3000..4000]);
    assert!(server.seen.lock().unwrap()[0].2);
    assert!(!storage.seen.lock().unwrap()[0].2);
    // The file grew since it was listed.
    let changed = dav.read("a.xp3", &version(4000, ""), 0, &mut read);
    assert_eq!(changed, Err(Failure::Changed));
    // Without consent an encrypted server cannot lead to an open one either.
    let open = reqwest::Url::parse(&storage.address).unwrap();
    assert!(webdav::may_follow(&open, true) && !webdav::may_follow(&open, false));
}

// spec: HOST-NET-5
#[test]
fn webdav_recognizes_servers_without_ranges_and_other_answers() {
    let server = serve(|_, path, range, stream| match path {
        "/dav/whole" => reply(stream, "200 OK", "", &[7; 100]),
        "/dav/tag" => {
            let (from, to) = range.unwrap();
            let headers = format!("Content-Range: bytes {from}-{to}/100\r\nETag: \"v2\"\r\n");
            reply(stream, "206 Partial Content", &headers, &[7; 10]);
        }
        "/dav/busy" => reply(stream, "429 Too Many Requests", "", b""),
        "/dav/locked" => reply(stream, "401 Unauthorized", "", b""),
        _ => reply(stream, "404 Not Found", "", b""),
    });
    let dav = webdav::WebDav::new(&server.address, "", "", true).unwrap();
    let mut ten = [0; 10];
    let mut read = |path, tag| dav.read(path, &version(100, tag), 0, &mut ten);
    assert_eq!(read("whole", ""), Err(Failure::Unsupported));
    assert_eq!(read("tag", "\"v2\""), Ok(()));
    assert_eq!(read("tag", "v2"), Ok(()));
    assert_eq!(read("tag", "\"v1\""), Err(Failure::Changed));
    assert_eq!(read("busy", ""), Err(Failure::Busy));
    assert!(matches!(read("locked", ""), Err(Failure::Denied(_))));
    assert_eq!(read("gone", ""), Err(Failure::Missing));
    let mut all = [0; 100];
    assert_eq!(dav.read("whole", &version(100, ""), 0, &mut all), Ok(()));
    assert!(!server.seen.lock().unwrap().iter().any(|(_, _, sent)| *sent));
}

// spec: HOST-NET-5
#[test]
fn webdav_refuses_what_is_not_a_whole_listing() {
    let entry = |href: &str, rest: &str| {
        format!("<response><href>{href}</href><propstat><prop>{rest}</prop></propstat></response>")
    };
    let folder = entry("/dav/", "<resourcetype><collection/></resourcetype>");
    let whole = |entries: &str| format!("<multistatus xmlns=\"DAV:\">{entries}</multistatus>");
    let bodies = [
        ("200 OK", "<html><body>Sign in</body></html>".to_owned()),
        ("207 Multi-Status", String::new()),
        ("207 Multi-Status", whole("")),
        ("207 Multi-Status", whole(&entry("/other/", ""))),
        (
            "207 Multi-Status",
            format!("<multistatus xmlns=\"DAV:\">{folder}"),
        ),
    ];
    for (status, body) in bodies {
        let server = serve(move |_, _, _, stream| reply(stream, status, "", body.as_bytes()));
        let dav = webdav::WebDav::new(&server.address, "", "", true).unwrap();
        assert!(matches!(dav.list(""), Err(Failure::Unreachable(_))));
    }
    // A file of unknown size shows while browsing but cannot be played.
    let listing = whole(&(folder + &entry("/dav/notes", "<resourcetype/>")));
    let server = serve(move |_, _, _, s| reply(s, "207 Multi-Status", "", listing.as_bytes()));
    let dav = webdav::WebDav::new(&server.address, "", "", true).unwrap();
    assert!(dav.list("").unwrap()[0].unsized_file);
    assert_eq!(walk(&dav, "", |_| true), Err(Failure::Unsupported));
}

// spec: HOST-NET-4
#[test]
fn webdav_recognizes_a_change_by_its_time() {
    let server = serve(|_, _, range, stream| {
        let (from, to) = range.unwrap();
        let headers = format!(
            "Content-Range: bytes {from}-{to}/100\r\n\
             Last-Modified: Tue, 01 Dec 2026 00:00:10 GMT\r\n"
        );
        reply(stream, "206 Partial Content", &headers, &[7; 10]);
    });
    let dav = webdav::WebDav::new(&server.address, "", "", true).unwrap();
    let read = |modified| {
        let version = Version {
            size: 100,
            modified,
            tag: String::new(),
        };
        dav.read("a", &version, 0, &mut [0; 10])
    };
    assert_eq!(read(1_796_083_210), Ok(()));
    assert_eq!(read(1_796_083_209), Err(Failure::Changed));
    assert_eq!(read(0), Ok(()));
}

/// A WebDAV server with `files`, whose bytes derive from their paths as those of
/// [`Fake`] do. An empty list is a server whose drive is missing.
fn dav(files: Arc<Mutex<Vec<(&'static str, u64)>>>) -> Server {
    serve(move |method, path, range, stream| {
        let path = path.trim_start_matches("/dav").trim_matches('/');
        let fake = Fake(files.lock().unwrap().clone());
        if method == "PROPFIND" {
            let mut body = format!(
                "<multistatus xmlns=\"DAV:\"><response><href>/dav/{path}/</href></response>"
            );
            for child in fake.list(path).unwrap() {
                let kind = if child.directory { "<collection/>" } else { "" };
                body += &format!(
                    "<response><href>/dav/{path}/{}</href><resourcetype>{kind}</resourcetype>\
                     <getcontentlength>{}</getcontentlength></response>",
                    child.name, child.version.size
                );
            }
            body += "</multistatus>";
            return reply(stream, "207 Multi-Status", "", body.as_bytes());
        }
        let Some((_, size)) = fake.0.iter().find(|(name, _)| *name == path) else {
            return reply(stream, "404 Not Found", "", b"");
        };
        let data: Vec<u8> = (0..*size).map(|i| (path.len() as u64 + i) as u8).collect();
        part(stream, &data, range.unwrap());
    })
}

/// Makes `server` the one that games added by [`add`] come from.
fn configure(home: &Home, address: String) {
    let config = Config {
        servers: vec![super::Server {
            id: "server".into(),
            kind: Kind::WebDav,
            name: String::new(),
            address,
            username: String::new(),
            allow_http: true,
        }],
        ..Config::default()
    };
    home.save_config(&config).unwrap();
}

// spec: HOST-NET-6
#[test]
fn a_start_follows_the_server_but_not_a_missing_drive() {
    let home = home("start");
    let id = add(&home, "vn/a");
    let files = Arc::new(Mutex::new(vec![
        ("vn/a/game.exe", 3000),
        ("vn/a/data/voice.xp3", 8 * MIB),
        ("vn/a/patch.dll", 500),
    ]));
    let server = dav(files.clone());
    configure(&home, server.address);
    let folder = home.imports().join(&id).join("a");
    let exe = folder.join("game.exe");
    let network = Network::default();
    let start = || {
        network
            .refresh(&home, &exe, &[], &[], || true)
            .map(|started| started.map(|ready| ready.id))
    };
    assert_eq!(start(), Ok(Some(id.clone())));
    let patch = fs::read(folder.join("patch.dll")).unwrap();
    assert_eq!(patch[0], "vn/a/patch.dll".len() as u8);
    // An empty mount point and a folder with other things in it.
    for wrong in [vec![], vec![("vn/a/readme.txt", 5)]] {
        let good = std::mem::replace(&mut *files.lock().unwrap(), wrong);
        assert_eq!(start(), Ok(Some(id.clone())));
        assert!(exe.exists() && folder.join("data/voice.xp3").exists());
        *files.lock().unwrap() = good;
    }
    // Nobody listens there: the last listing still starts the game.
    configure(&home, "http://127.0.0.1:9/dav".into());
    assert_eq!(start(), Ok(Some(id)));
    // Not without the files that the host reads.
    let origin = home.games().unwrap().remove(0);
    let store = network.open(&home, &origin.0, &origin.1, 0).unwrap();
    files.lock().unwrap().push(("vn/a/new.dll", 10));
    let mut listing = walk(&Fake(files.lock().unwrap().clone()), "vn/a", |_| true).unwrap();
    listing.sort_by(|a, b| a.path.cmp(&b.path));
    store.update(&listing).unwrap();
    drop(store);
    assert_eq!(start(), Err("network_unreachable".into()));
    assert!(
        network
            .refresh(&home, Path::new("/x/game.exe"), &[], &[], || true)
            .unwrap()
            .is_none()
    );
    fs::remove_dir_all(&home.0).unwrap();
}

/// A server in memory, with a file's bytes derived from its path.
struct Fake(Vec<(&'static str, u64)>);

impl Remote for Fake {
    fn list(&self, path: &str) -> Result<Vec<Listed>, Failure> {
        let mut children = BTreeMap::new();
        for (file, size) in &self.0 {
            let below = join(path, "");
            let below = if below.is_empty() { below } else { below + "/" };
            let Some(rest) = file.strip_prefix(&below) else {
                continue;
            };
            let (name, directory) = match rest.split_once('/') {
                Some((name, _)) => (name, true),
                None => (rest, false),
            };
            let version = version(if directory { 0 } else { *size }, "");
            children.insert(
                name,
                Listed {
                    name: name.into(),
                    directory,
                    version,
                    unsized_file: false,
                },
            );
        }
        Ok(children.into_values().collect())
    }
    fn read(&self, path: &str, _: &Version, at: u64, bytes: &mut [u8]) -> Result<(), Failure> {
        let first = path.len() as u64 + at;
        for (i, byte) in bytes.iter_mut().enumerate() {
            *byte = (first + i as u64) as u8;
        }
        Ok(())
    }
    fn version(&self, _: &str) -> Result<Option<Version>, Failure> {
        unreachable!("a server that nothing writes to")
    }
    fn create(&self, _: &str, _: &[u8]) -> Result<(), Failure> {
        unreachable!("a server that nothing writes to")
    }
    fn rename(&self, _: &str, _: &str, _: bool) -> Result<(), Failure> {
        unreachable!("a server that nothing writes to")
    }
    fn delete(&self, _: &str) -> Result<(), Failure> {
        unreachable!("a server that nothing writes to")
    }
    fn create_folder(&self, _: &str) -> Result<(), Failure> {
        unreachable!("a server that nothing writes to")
    }
}

fn home(name: &str) -> Home {
    let root = std::env::temp_dir().join(format!("hitode-network-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("imports")).unwrap();
    Home(root.canonicalize().unwrap())
}

const MIB: u64 = 1024 * 1024;

fn add(home: &Home, game: &'static str) -> String {
    let files = vec![
        (game, 0),
        ("vn/a/game.exe", 3000),
        ("vn/a/data/voice.xp3", 8 * MIB),
        ("vn/a/@eaDir/thumb", 10),
        ("vn/b/game.exe", 3000),
        ("vn/b/data/voice.xp3", 8 * MIB),
    ];
    let folder = create(
        home,
        "server",
        game,
        Arc::new(Fake(files)),
        true,
        &AtomicBool::new(false),
        |_| {},
    )
    .unwrap();
    let id = folder.parent().unwrap().file_name().unwrap();
    id.to_string_lossy().into_owned()
}

// spec: HOST-NET-6
#[test]
fn adding_a_game_takes_only_what_the_host_reads() {
    let home = home("add");
    let id = add(&home, "vn/a");
    let folder = home.imports().join(&id).join("a");
    let exe = fs::read(folder.join("game.exe")).unwrap();
    assert_eq!(exe.len(), 3000);
    assert_eq!(exe[0], "vn/a/game.exe".len() as u8);
    use std::os::unix::fs::MetadataExt;
    let voice = fs::metadata(folder.join("data/voice.xp3")).unwrap();
    assert_eq!((voice.len(), voice.blocks()), (8 * MIB, 0));
    assert!(!folder.join("@eaDir").exists());
    let (found, origin) = copy_of(&home, &folder.join("game.exe")).unwrap().unwrap();
    assert_eq!((found, origin.path.as_str()), (id, "vn/a"));
    assert!(
        copy_of(&home, Path::new("/elsewhere/game.exe"))
            .unwrap()
            .is_none()
    );

    let cancelled = AtomicBool::new(true);
    let fake = Arc::new(Fake(vec![("vn/a/game.exe", 3000)]));
    let stopped = create(&home, "server", "vn/a", fake, true, &cancelled, |_| {});
    assert_eq!(stopped, Err("cancelled".into()));
    assert_eq!(fs::read_dir(home.imports()).unwrap().count(), 1);
    assert_eq!(home.games().unwrap().len(), 1);
    fs::remove_dir_all(&home.0).unwrap();
}

// spec: HOST-NET-7
#[test]
fn games_share_one_limit_and_the_oldest_gives_way() {
    let home = home("limit");
    let network = Network::default();
    let ids = [add(&home, "vn/a"), add(&home, "vn/b")];
    for (age, id) in ids.iter().enumerate() {
        let mut origin = home.origin(id).unwrap().unwrap();
        origin.last_used = age as u64;
        home.save_origin(id, &origin).unwrap();
        // The server is unknown here, so this fills the cache by hand.
        let store = Store::open(
            home.imports().join(id).join(&origin.folder),
            home.dir().join(id).join("manifest"),
            u64::MAX,
            Box::new(Folder {
                home: home.clone(),
                server: origin.server,
                path: origin.path,
                remote: OnceLock::from(Arc::new(Fake(Vec::new())) as Arc<dyn Remote>),
            }),
        )
        .unwrap();
        let voice = home
            .imports()
            .join(id)
            .join(&origin.folder)
            .join("data/voice.xp3");
        let file = store.of_path(&voice).unwrap();
        let mut bytes = vec![0; 8 * MIB as usize];
        store.read(&file, 0, &mut bytes).unwrap();
        assert_eq!(store.evictable(), 8 * MIB);
    }
    let held = |id: &str| {
        let origin = home.origin(id).unwrap().unwrap();
        let store = network.open(&home, id, &origin, u64::MAX).unwrap();
        store.evictable()
    };
    // A third game gets half of 20 MiB; the others keep the other half.
    assert_eq!(network.make_room(&home, "third", 20 * MIB), Ok(10 * MIB));
    assert_eq!(held(&ids[0]), 2 * MIB);
    assert_eq!(held(&ids[1]), 8 * MIB);
    // The game to play is not asked for room, and gets what others leave.
    assert_eq!(network.make_room(&home, &ids[1], 20 * MIB), Ok(18 * MIB));
    assert_eq!(held(&ids[1]), 8 * MIB);
    // A limit that everything fits into takes nothing away.
    assert_eq!(network.shrink(&home, "", 10 * MIB), Ok(10 * MIB));
    // One damaged game does not stop the others.
    fs::write(home.dir().join(&ids[0]).join("origin.json"), b"{").unwrap();
    assert_eq!(network.shrink(&home, "", 4 * MIB), Ok(4 * MIB));
    fs::remove_dir_all(&home.0).unwrap();
}

// spec: HOST-NET-8
#[test]
fn a_changed_server_loses_its_stored_password() {
    let home = home("password");
    let server = super::Server {
        id: String::new(),
        kind: Kind::WebDav,
        name: String::new(),
        address: "https://nas.example/dav".into(),
        username: "me".into(),
        allow_http: false,
    };
    let mut saved = save_server(&home, server, Some("secret".to_owned().into())).unwrap();
    assert_eq!(saved.name, saved.address);
    let password = |server: &super::Server| home.password(server).unwrap();
    let is_secret = |server: &super::Server| password(server).is_some_and(|p| *p == "secret");
    assert!(is_secret(&saved));
    saved.name = "NAS".into();
    save_server(&home, saved.clone(), None).unwrap();
    assert!(is_secret(&saved));
    let config = fs::read_to_string(home.dir().join("config.json")).unwrap();
    assert!(!config.contains("secret"));
    let mut other = saved.clone();
    other.address = "https://other.example/dav".into();
    // A save that stops halfway pairs neither server with the other's password.
    let blocked = home.dir().join("config.json.tmp");
    fs::create_dir(&blocked).unwrap();
    save_server(&home, other.clone(), Some("new".to_owned().into())).unwrap_err();
    assert_eq!(home.config().unwrap().servers, [saved.clone()]);
    assert!(password(&saved).is_none());
    fs::remove_dir(&blocked).unwrap();
    save_server(&home, saved.clone(), Some("secret".to_owned().into())).unwrap();
    save_server(&home, other.clone(), None).unwrap();
    assert!(password(&other).is_none() && home.secrets().unwrap().is_empty());
    fs::remove_dir_all(&home.0).unwrap();
}

// spec: HOST-NET-9
#[test]
fn a_save_snapshot_fetches_what_the_server_still_holds() {
    let home = home("snapshot");
    let id = add(&home, "vn/a");
    let server = serve(|_, path, range, stream| {
        assert_eq!(path, "/dav/vn/a/data/voice.xp3");
        let first = "vn/a/data/voice.xp3".len();
        let data: Vec<u8> = (0..8 * MIB as usize).map(|i| (first + i) as u8).collect();
        part(stream, &data, range.unwrap());
    });
    configure(&home, server.address);
    let folder = home.imports().join(&id).join("a");
    let voice = folder.join("data/voice.xp3");
    fs::write(folder.join("save.dat"), b"mine").unwrap();
    let mut reader = Reader::new(&home.0);
    assert_eq!(reader.read(&folder.join("save.dat")).unwrap(), b"mine");
    assert_eq!(server.seen.lock().unwrap().len(), 0);
    let bytes = reader.read(&voice).unwrap();
    assert_eq!(bytes.len() as u64, 8 * MIB);
    let first = "vn/a/data/voice.xp3".len();
    assert!((0..bytes.len()).all(|i| bytes[i] == (first + i) as u8));
    drop(reader);
    fs::remove_dir_all(&home.0).unwrap();
}

/// Compares a server folder with a local copy of it:
/// `HITODE_NETWORK_SERVER='smb|127.0.0.1:4450|user|password|share/folder'` and
/// `HITODE_NETWORK_COPY=/path/to/folder`.
#[test]
#[ignore = "needs a server"]
fn a_real_server_gives_the_same_bytes() {
    let server = std::env::var("HITODE_NETWORK_SERVER").unwrap();
    let copy = PathBuf::from(std::env::var("HITODE_NETWORK_COPY").unwrap());
    let parts: Vec<_> = server.split('|').collect();
    let [kind, address, username, password, path] = parts[..] else {
        panic!("five fields");
    };
    let server = super::Server {
        id: String::new(),
        kind: if kind == "smb" {
            Kind::Smb
        } else {
            Kind::WebDav
        },
        name: String::new(),
        address: address.into(),
        username: username.into(),
        allow_http: true,
    };
    assert!(matches!(
        server.connect("wrong").unwrap().list(path),
        Err(Failure::Denied(_))
    ));
    let remote = server.connect(password).unwrap();
    assert!(!remote.list("").unwrap().is_empty());
    let missing = remote.read(&join(path, "missing"), &version(1, ""), 0, &mut [0]);
    assert_eq!(missing, Err(Failure::Missing));
    let mut files = 0;
    for entry in walk(&*remote, path, |_| true).unwrap() {
        let local = copy.join(&entry.path);
        assert_eq!(local.is_dir(), entry.directory, "{}", entry.path);
        if entry.directory || entry.version.size == 0 {
            continue;
        }
        let expected = fs::read(local).unwrap();
        assert_eq!(expected.len() as u64, entry.version.size);
        // Four readers at once, as the store has.
        std::thread::scope(|scope| {
            for reader in 0..4 {
                let (entry, expected, remote) = (&entry, &expected, &remote);
                scope.spawn(move || {
                    for (i, chunk) in expected.chunks(1 << 20).enumerate() {
                        if i % 4 == reader {
                            let mut bytes = vec![0; chunk.len()];
                            let at = (i as u64) << 20;
                            let path = join(path, &entry.path);
                            remote.read(&path, &entry.version, at, &mut bytes).unwrap();
                            assert!(bytes == chunk, "{path} at {at}");
                        }
                    }
                });
            }
        });
        files += 1;
        let mut stale = entry.version.clone();
        stale.size += 1;
        let changed = remote.read(&join(path, &entry.path), &stale, 0, &mut [0]);
        assert_eq!(changed, Err(Failure::Changed));
    }
    assert!(files > 0);
    write_to(&*remote, path);
}

/// Saves on a real server as the launcher does, in the folder of
/// `HITODE_NETWORK_SERVER`.
fn write_to(remote: &dyn Remote, folder: &str) {
    let folder = join(folder, "書き込み");
    remote.create_folder(&folder).unwrap();
    let path = join(&folder, "セーブ 1.dat");
    let read = |version: &Version| {
        let mut bytes = vec![0; version.size as usize];
        remote.read(&path, version, 0, &mut bytes).map(|()| bytes)
    };
    let large = vec![9; 5 << 20];
    assert_eq!(remote.version(&path), Ok(None));
    let new = staged(&path, "1");
    remote.create(&new, &large).unwrap();
    assert_eq!(remote.create(&new, b"other"), Err(Failure::Changed));
    let listing = remote.list(&folder).unwrap();
    assert!(listing.iter().all(|file| litter(&file.name)));
    remote.rename(&new, &path, false).unwrap();
    let first = remote.version(&path).unwrap().unwrap();
    assert!(read(&first).unwrap() == large);
    assert_eq!(remote.list(&folder).unwrap()[0].version, first);

    remote.create(&new, b"second").unwrap();
    assert_eq!(remote.rename(&new, &path, false), Err(Failure::Changed));
    remote.rename(&new, &path, true).unwrap();
    let second = remote.version(&path).unwrap().unwrap();
    assert_eq!(read(&second).unwrap(), b"second");
    remote.create(&new, b"third").unwrap();
    remote.delete(&new).unwrap();
    assert_eq!(remote.delete(&new), Err(Failure::Missing));
    assert!(remote.version(&folder).is_err());
    let left = remote.list(&folder).unwrap();
    assert_eq!((left.len(), &left[0].version), (1, &second));
}

// spec: HOST-NET-11
#[test]
fn webdav_names_why_a_write_failed() {
    // What the server answers to a write, and the result.
    let part = |status: &str| {
        format!(
            "<multistatus xmlns=\"DAV:\"><response><href>/dav/1.sav</href>\
             <status>HTTP/1.1 {status}</status></response></multistatus>"
        )
    };
    let denied = || Failure::Denied(String::new());
    let refused = Failure::Refused(reqwest::StatusCode::MULTI_STATUS);
    let cases = [
        ("201 Created", String::new(), Ok(())),
        ("423 Locked", String::new(), Err(Failure::InUse)),
        (
            "412 Precondition Failed",
            String::new(),
            Err(Failure::Changed),
        ),
        ("405 Method Not Allowed", String::new(), Err(denied())),
        ("302 Found", String::new(), Err(denied())),
        // These answers count as successes in HTTP.
        ("207 Multi-Status", part("423 Locked"), Err(Failure::InUse)),
        ("207 Multi-Status", part("403 Forbidden"), Err(refused)),
    ];
    for (status, body, expected) in cases {
        let elsewhere = serve(|_, _, _, stream| reply(stream, "201 Created", "", b""));
        let location = format!("Location: {}/x\r\n", elsewhere.address);
        let server = serve(move |method, path, _, stream| {
            assert_eq!((method, path), ("MOVE", "/dav/new"));
            reply(stream, status, &location, body.as_bytes());
        });
        let dav = webdav::WebDav::new(&server.address, "", "", true).unwrap();
        match (dav.rename("new", "1.sav", true), &expected) {
            (Err(Failure::Denied(_)), Err(Failure::Denied(_))) => {}
            (result, _) => assert_eq!(result, expected, "{status}"),
        }
        // A save goes to no server that the player did not enter.
        assert!(elsewhere.seen.lock().unwrap().is_empty());
    }
}

// spec: HOST-NET-11
#[test]
fn webdav_asks_about_one_file() {
    let entry = |name: &str, rest: &str| {
        format!(
            "<multistatus xmlns=\"DAV:\"><response><href>/dav/{name}</href>{rest}\
             </response></multistatus>"
        )
    };
    let server = serve(move |method, path, _, stream| {
        assert_eq!(method, "PROPFIND");
        let body = match path {
            "/dav/1.sav" => entry("1.sav", "<getcontentlength>9</getcontentlength>"),
            "/dav/folder" => entry("folder/", "<resourcetype><collection/></resourcetype>"),
            "/dav/notes" => entry("notes", ""),
            "/dav/other" => entry("1.sav", "<getcontentlength>9</getcontentlength>"),
            _ => return reply(stream, "404 Not Found", "", b""),
        };
        reply(stream, "207 Multi-Status", "", body.as_bytes());
    });
    let dav = webdav::WebDav::new(&server.address, "", "", true).unwrap();
    assert_eq!(dav.version("1.sav"), Ok(Some(version(9, ""))));
    assert_eq!(dav.version("gone"), Ok(None));
    assert_eq!(dav.version("folder"), Err(Failure::Changed));
    assert_eq!(dav.version("notes"), Err(Failure::Unsupported));
    assert!(matches!(dav.version("other"), Err(Failure::Unreachable(_))));
}

// spec: HOST-NET-5
#[test]
fn an_unencrypted_address_always_needs_consent() {
    let server = serve(|_, _, _, stream| reply(stream, "200 OK", "", b"x"));
    let refused = |address: &str| webdav::WebDav::new(address, "me", "secret", false).err();
    assert_eq!(refused(&server.address), Some(Failure::Insecure));
    assert_eq!(refused("http://nas.example/dav"), Some(Failure::Insecure));
    assert!(matches!(
        refused("nas.example/dav"),
        Some(Failure::Address(_))
    ));
    assert!(server.seen.lock().unwrap().is_empty());
}

// spec: HOST-NET-4
#[test]
fn webdav_notices_a_file_that_grew_without_a_length() {
    let chunked = "HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n\
                   6\r\nlonger\r\n0\r\n\r\n";
    let server = serve(move |_, _, range, stream| match range {
        Some((0, _)) => stream.write_all(chunked.as_bytes()).unwrap(),
        _ => reply(
            stream,
            "206 Partial Content",
            "Content-Range: bytes 1-2/*\r\n",
            b"on",
        ),
    });
    let dav = webdav::WebDav::new(&server.address, "", "", true).unwrap();
    let read = |size, at, bytes: &mut [u8]| dav.read("a", &version(size, ""), at, bytes);
    assert_eq!(read(3, 0, &mut [0; 3]), Err(Failure::Changed));
    assert_eq!(read(6, 0, &mut [0; 6]), Ok(()));
    assert_eq!(read(6, 1, &mut [0; 2]), Err(Failure::Unsupported));
}

// spec: HOST-NET-7
#[test]
fn a_snapshot_stays_within_the_shared_limit() {
    let home = home("snapshot-limit");
    let id = add(&home, "vn/a");
    let server = dav(Arc::new(Mutex::new(vec![("vn/a/data/voice.xp3", 8 * MIB)])));
    configure(&home, server.address);
    let mut config = home.config().unwrap();
    config.limit = 2 * MIB;
    home.save_config(&config).unwrap();
    let voice = home.imports().join(&id).join("a/data/voice.xp3");
    let mut reader = Reader::new(&home.0);
    assert_eq!(reader.read(&voice).unwrap().len() as u64, 8 * MIB);
    let store = reader.store.take().unwrap();
    let started = std::time::Instant::now();
    while store.evictable() > 2 * MIB {
        assert!(started.elapsed() < Duration::from_secs(20));
        std::thread::sleep(Duration::from_millis(5));
    }
    drop(store);
    // Without its manifest nothing can say which bytes are missing.
    fs::write(home.dir().join(&id).join("manifest"), b"damaged").unwrap();
    Reader::new(&home.0).read(&voice).unwrap_err();
    fs::remove_dir_all(&home.0).unwrap();
}

// spec: HOST-NET-6
#[test]
fn a_whole_server_can_be_one_game() {
    let home = home("root");
    configure(&home, "https://nas.example/dav/Star%20Island/".into());
    let mut server = home.config().unwrap().servers.remove(0);
    save_server(&home, server.clone(), None).unwrap();
    let files = || Arc::new(Fake(vec![("game.exe", 3000), ("data/voice.xp3", MIB)]));
    let go = AtomicBool::new(false);
    let folder = create(&home, "server", "", files(), true, &go, |_| {}).unwrap();
    assert_eq!(folder.file_name().unwrap(), "Star Island");
    assert!(folder.join("game.exe").exists() && folder.join("data/voice.xp3").exists());
    server.name = "NAS: home".into();
    save_server(&home, server, None).unwrap();
    let folder = create(&home, "server", "", files(), true, &go, |_| {}).unwrap();
    assert_eq!(folder.file_name().unwrap(), "NAS_ home");
    fs::remove_dir_all(&home.0).unwrap();
}

// spec: HOST-LIB-14
#[test]
fn only_copies_from_a_server_are_backed_by_one() {
    let home = home("backs");
    let copy = home.imports().join(add(&home, "vn/a"));
    assert!(backs(&home.0, &copy.join("a")));
    let local = home.imports().join("0123456789abcdef/Novel");
    fs::create_dir_all(&local).unwrap();
    assert!(!backs(&home.0, &local));
    assert!(!backs(&home.0, &copy.join("gone")));
    fs::remove_dir_all(&home.0).unwrap();
}

// spec: HOST-NET-6
#[test]
fn an_addition_that_never_reached_the_library_goes_away() {
    let home = home("unfinished");
    let [joined, stopped, lost] = ["vn/a", "vn/b", "vn/a"].map(|game| add(&home, game));
    let game = |id: &str, name: &str| LibraryGame {
        id: id.into(),
        folder: home.imports().join(id).join(name),
        exe: "game.exe".into(),
        ..LibraryGame::default()
    };
    // The launcher ended right after the library got its game.
    let library = [game(&joined, "a")];
    // Only its bookkeeping is left of another one.
    fs::remove_dir_all(home.imports().join(&lost)).unwrap();
    settle(&home.0, &library).unwrap();
    assert_eq!(home.origin(&joined).unwrap().unwrap().unfinished, None);
    for id in [&stopped, &lost] {
        assert!(!home.imports().join(id).exists() && !home.dir().join(id).exists());
    }
    // It is one of the library's from now on.
    settle(&home.0, &[]).unwrap();
    assert!(home.imports().join(&joined).join("a/game.exe").exists());
    fs::remove_dir_all(&home.0).unwrap();
}

// spec: HOST-NET-6
#[test]
fn a_patched_program_does_not_vouch_for_the_drive() {
    let home = home("patched");
    let id = add(&home, "vn/a");
    let files = vec![("vn/a/game.exe", 3000), ("vn/a/data/voice.xp3", 8 * MIB)];
    let files = Arc::new(Mutex::new(files));
    configure(&home, dav(files.clone()).address);
    let folder = home.imports().join(&id).join("a");
    let exe = folder.join("game.exe");
    fs::remove_file(&exe).unwrap();
    fs::write(&exe, b"patched").unwrap();
    // Another folder of the server is mounted there now.
    *files.lock().unwrap() = vec![("vn/a/readme.txt", 5)];
    let network = Network::default();
    network.refresh(&home, &exe, &[], &[], || true).unwrap();
    assert!(folder.join("data/voice.xp3").exists() && !folder.join("readme.txt").exists());
    fs::remove_dir_all(&home.0).unwrap();
}
