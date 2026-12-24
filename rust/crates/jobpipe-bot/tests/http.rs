//! The server over real loopback sockets.
#![allow(clippy::unwrap_used)] // a failed unwrap is a failed test

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{Shutdown, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
use std::time::{Duration, Instant};

use jobpipe_bot::http::{Fail, Response, Router, Server, ServerCfg, guarded};
use serde_json::{Value, json};

const MS: Duration = Duration::from_millis(1);

struct Client(BufReader<TcpStream>);

struct Answer {
    status: u16,
    head: String,
    body: Vec<u8>,
}

impl Answer {
    fn text(&self) -> &str {
        std::str::from_utf8(&self.body).unwrap()
    }
}

impl Client {
    fn new(server: &Server) -> Self {
        let stream = TcpStream::connect(server.addr()).unwrap();
        stream.set_read_timeout(Some(MS * 10_000)).unwrap();
        Self(BufReader::new(stream))
    }

    fn write(&mut self, bytes: impl AsRef<[u8]>) -> &mut Self {
        self.0.get_mut().write_all(bytes.as_ref()).unwrap();
        self
    }

    /// The next answer; None when the server closed instead.
    fn read(&mut self) -> Option<Answer> {
        let mut head = String::new();
        while !head.ends_with("\r\n\r\n") {
            if self.0.read_line(&mut head).unwrap_or(0) == 0 {
                assert_eq!(head, "", "closed in the middle of an answer");
                return None;
            }
        }
        let length = head
            .lines()
            .find_map(|l| l.strip_prefix("Content-Length: "))
            .unwrap();
        let mut body = vec![0; length.parse().unwrap()];
        self.0.read_exact(&mut body).unwrap();
        let status = head[9..12].parse().unwrap();
        Some(Answer { status, head, body })
    }

    fn get(&mut self, path: &str) -> Answer {
        self.write(format!(
            "GET {path} HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer tok\r\n\r\n"
        ))
        .read()
        .unwrap()
    }

    fn post(&mut self, path: &str, kind: &str, body: &[u8]) -> Answer {
        let n = body.len();
        self.write(format!(
            "POST {path} HTTP/1.1\r\nAuthorization: Bearer tok\r\nContent-Type: {kind}\r\nContent-Length: {n}\r\n\r\n"
        ))
        .write(body)
        .read()
        .unwrap()
    }

    fn closed(&mut self) -> bool {
        self.0.read(&mut [0]).unwrap_or(0) == 0
    }
}

fn quick() -> ServerCfg {
    ServerCfg {
        threads: 4,
        max_body: 1000,
        idle: MS * 3000,
        head: MS * 400,
        read: MS * 400,
        write: MS * 2000,
    }
}

fn server(cfg: ServerCfg, router: Router) -> Server {
    Server::start(("127.0.0.1", 0), cfg, router).unwrap()
}

fn routes() -> Router {
    Router::default()
        .get("/healthz", |_| {
            Ok(Response::json_status(503, &json!({"ok": false, "error": "é"})))
        })
        .get("/hello/{name}", |r| {
            let q = r.query("q").unwrap_or("-").to_owned();
            Ok(Response::json(&json!([r.param("name"), q])))
        })
        .post("/echo", |r| Ok(Response::json(&r.json::<Value>()?)))
        .post("/ignore", |_| Ok(Response::json(&json!({}))))
        .post(
            "/guarded",
            guarded("tok", |r| Ok(Response::text(200, r.body()?.len().to_string()))),
        )
        .post("/form", |r| {
            let form = r.multipart()?;
            let parts = form.parts().map(|p| json!([p.name, p.filename, p.data.len()]));
            Ok(Response::json(&parts.collect::<Vec<_>>()))
        })
        .get("/error", |_| Err(Fail::Error("the secret reason".into())))
        .get("/panic", |_| panic!("the secret reason"))
        .get("/missing", |_| Err(Response::status(404).into()))
}

#[test]
fn many_requests_on_one_connection() {
    let s = server(quick(), routes());
    let mut c = Client::new(&s);
    let r = c.get("/healthz");
    assert_eq!((r.status, r.text()), (503, "{\"error\": \"é\", \"ok\": false}"));
    assert!(
        r.head
            .contains("\r\nContent-Type: application/json; charset=utf-8\r\n"),
        "{}",
        r.head
    );
    assert_eq!(c.get("/hello/a%20b?q=c%2Bd+e").text(), "[\"a b\", \"c+d e\"]");
    assert_eq!(
        c.post("/echo", "application/json", b"{\"a\":1}").text(),
        "{\"a\": 1}"
    );
    assert_eq!(c.post("/ignore", "text/plain", b"nobody reads this").status, 200);
    // two requests in one packet
    c.write("GET /hello/1 HTTP/1.1\r\n\r\nGET /hello/2 HTTP/1.1\r\n\r\n");
    assert_eq!(c.read().unwrap().text(), "[\"1\", \"-\"]");
    assert_eq!(c.read().unwrap().text(), "[\"2\", \"-\"]");

    let r = c.write("HEAD /hello/1 HTTP/1.1\r\nConnection: close\r\n\r\n");
    let mut all = String::new();
    r.0.read_to_string(&mut all).unwrap();
    assert!(
        all.contains("Content-Length: 10\r\n") && all.ends_with("Connection: close\r\n\r\n"),
        "{all}"
    );
    assert!(s.stop(MS * 5000));
}

#[test]
fn errors_say_what_aiohttp_says() {
    let s = server(quick(), routes());
    let mut c = Client::new(&s);
    let r = c.get("/nowhere");
    assert_eq!((r.status, r.text()), (404, "404: Not Found"));
    let r = c.get("/echo");
    assert_eq!((r.status, r.text()), (405, "405: Method Not Allowed"));
    assert!(r.head.contains("\r\nAllow: POST\r\n"));
    assert_eq!(c.get("/missing").status, 404);

    for (path, kind) in [("/error", "error"), ("/panic", "panic")] {
        for _ in 0..6 {
            // more than there are threads: none of them is lost
            let mut c = Client::new(&s);
            let r = c.get(path);
            assert_eq!(
                (r.status, r.text()),
                (500, "500 Internal Server Error\n\nServer got itself in trouble")
            );
            assert!(c.closed(), "{kind}");
        }
    }
    assert_eq!(
        Client::new(&s).post("/echo", "application/json", b"{").status,
        500
    );
    assert_eq!(
        c.get("/hello/x").status,
        200,
        "the first connection is still served"
    );

    c.write("POST /guarded HTTP/1.1\r\nContent-Length: 3\r\n\r\nabc");
    let r = c.read().unwrap();
    assert_eq!((r.status, r.text()), (401, "401: Unauthorized"));
    assert_eq!(c.post("/guarded", "", b"abc").text(), "3");
    assert!(s.stop(MS * 5000));
}

#[test]
fn bodies_have_a_limit() {
    let s = server(quick(), routes());
    let mut c = Client::new(&s);
    let chunked = "POST /guarded HTTP/1.1\r\nAuthorization: Bearer tok\r\nTransfer-Encoding: chunked\r\n\r\n";
    c.write(chunked)
        .write("5;ext=1\r\nabcde\r\n0A\r\n")
        .write("0123456789\r\n0\r\nTrailer: x\r\n\r\n");
    assert_eq!(c.read().unwrap().text(), "15");
    assert_eq!(c.post("/guarded", "", &[b'x'; 1000]).text(), "1000");
    let r = c.post("/guarded", "", &[b'x'; 1001]);
    assert_eq!(
        (r.status, r.text()),
        (413, "Maximum request body size 1000 exceeded.")
    );
    // the rest of the refused body was read, so the connection goes on
    c.write(chunked)
        .write(format!("3e9\r\n{}\r\n0\r\n\r\n", "x".repeat(1001)));
    assert_eq!(c.read().unwrap().status, 413);
    assert_eq!(c.get("/hello/x").status, 200);

    c.write("POST /guarded HTTP/1.1\r\nAuthorization: Bearer tok\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n");
    let mut line = String::new();
    c.0.read_line(&mut line).unwrap();
    c.0.read_line(&mut line).unwrap();
    assert_eq!(line, "HTTP/1.1 100 Continue\r\n\r\n");
    assert_eq!(c.write("ab").read().unwrap().text(), "2");

    for framing in [
        "Content-Length: 1\r\nTransfer-Encoding: chunked",
        "Content-Length: +1",
        "Content-Length: 1\r\nContent-Length: 1",
        "Transfer-Encoding: gzip",
        "Content-Length: 99999999999999999999999",
    ] {
        let mut c = Client::new(&s);
        c.write(format!("POST /echo HTTP/1.1\r\n{framing}\r\n\r\nx"));
        assert_eq!(c.read().unwrap().status, 400, "{framing}");
    }
    let mut c = Client::new(&s);
    c.write(chunked).write("zz\r\n");
    assert_eq!(c.read().unwrap().status, 400);
    assert!(c.closed());
    let mut c = Client::new(&s);
    c.write(format!("GET / HTTP/1.1\r\nX: {}", "x".repeat(40_000)));
    assert_eq!(c.read().unwrap().status, 400);
    assert!(s.stop(MS * 5000));
}

#[test]
fn a_form_part_may_be_as_large_as_a_plain_body() {
    let s = server(quick(), routes());
    let mut c = Client::new(&s);
    let form = |a: usize, b: usize| {
        let (a, b) = ("j".repeat(a), "s".repeat(b));
        format!(
            "--XX\r\nContent-Disposition: form-data; name=\"json\"\r\nContent-Type: application/json\r\n\r\n{a}\r\n\
             --XX\r\nContent-Disposition: form-data; name=\"screenshot\"; filename=\"shot.png\"\r\n\r\n{b}\r\n--XX--\r\n"
        )
    };
    let kind = "multipart/form-data; boundary=\"XX\"";
    let r = c.post("/form", kind, form(900, 1000).as_bytes());
    assert_eq!(
        r.text(),
        "[[\"json\", null, 900], [\"screenshot\", \"shot.png\", 1000]]"
    );
    assert_eq!(c.post("/form", kind, form(1, 1001).as_bytes()).status, 413);
    assert_eq!(c.post("/form", kind, &form(1, 1).as_bytes()[..90]).status, 400);
    assert_eq!(c.post("/form", "application/json", b"{}").status, 400);
    assert!(s.stop(MS * 5000));
}

#[test]
fn a_slow_client_costs_only_its_own_thread() {
    let s = server(quick(), routes());
    let slow: Vec<Client> = (0..3)
        .map(|_| {
            let mut c = Client::new(&s);
            c.write("GET /hello/slow HT");
            c
        })
        .collect();
    assert_eq!(
        Client::new(&s).get("/hello/x").status,
        200,
        "served while three wait"
    );
    for mut c in slow {
        assert_eq!(c.read().unwrap().status, 408, "the head must come in time");
    }
    let mut c = Client::new(&s);
    c.write("POST /echo HTTP/1.1\r\nContent-Length: 100\r\n\r\n{");
    assert_eq!(c.read().unwrap().status, 408);
    assert!(c.closed());
    // slow but moving: the limit is for silence, not for the whole body
    let mut c = Client::new(&s);
    c.write("POST /echo HTTP/1.1\r\nContent-Length: 7\r\n\r\n");
    for b in "{\"a\":1}".chars() {
        std::thread::sleep(MS * 100);
        c.write(b.to_string());
    }
    assert_eq!(c.read().unwrap().status, 200);
    // a client that leaves in the middle
    Client::new(&s).write("POST /echo HTTP/1.1\r\nContent-Length: 100\r\n\r\n{");
    assert_eq!(Client::new(&s).get("/hello/x").status, 200);
    assert!(s.stop(MS * 5000));
}

#[test]
fn idle_connections_give_way_when_all_threads_are_taken() {
    let s = server(quick(), routes());
    let mut idle: Vec<Client> = (0..4).map(|_| Client::new(&s)).collect();
    for c in &mut idle {
        assert_eq!(c.get("/hello/x").status, 200);
    }
    let began = Instant::now();
    assert_eq!(Client::new(&s).get("/hello/y").status, 200);
    assert!(
        began.elapsed() < MS * 2500,
        "before the idle limit of 3 s: {:?}",
        began.elapsed()
    );
    assert!(s.stop(MS * 5000));
}

/// `count` long polls that wait for a task which `tasks` holds.
fn leases(tasks: &Arc<AtomicUsize>, looks: &Arc<AtomicUsize>) -> Router {
    let (tasks, looks) = (tasks.clone(), looks.clone());
    Router::default().get("/lease", move |r| {
        let wait = r.query("wait").unwrap_or("25").parse::<f64>()?;
        let task = r.wait_for(Duration::from_secs_f64(wait), MS * 50, || {
            looks.fetch_add(1, SeqCst);
            #[allow(deprecated)] // its new name is younger than our MSRV
            Ok(tasks.fetch_update(SeqCst, SeqCst, |n| n.checked_sub(1)).ok())
        })?;
        Ok(Response::json(&json!({"task": task.map(|_| "work")})))
    })
}

#[test]
fn long_polls_run_side_by_side() {
    let (tasks, looks) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
    let s = server(
        ServerCfg {
            threads: 8,
            ..quick()
        },
        leases(&tasks, &looks),
    );
    let began = Instant::now();
    let mut waiting: Vec<Client> = (0..7)
        .map(|_| {
            let mut c = Client::new(&s);
            c.write("GET /lease?wait=1.5 HTTP/1.1\r\n\r\n");
            c
        })
        .collect();
    std::thread::sleep(MS * 300);
    tasks.store(3, SeqCst);
    let answers: Vec<String> = waiting
        .iter_mut()
        .map(|c| c.read().unwrap().text().to_owned())
        .collect();
    assert_eq!(answers.iter().filter(|a| *a == "{\"task\": \"work\"}").count(), 3);
    assert_eq!(answers.iter().filter(|a| *a == "{\"task\": null}").count(), 4);
    let took = began.elapsed();
    assert!(
        took > MS * 1400 && took < MS * 2500,
        "not one after another: {took:?}"
    );
    assert_eq!(Client::new(&s).get("/lease?wait=x").status, 500);
    assert!(s.stop(MS * 5000));
}

#[test]
fn a_client_that_hung_up_is_given_no_task() {
    let (tasks, looks) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
    let s = server(quick(), leases(&tasks, &looks));
    let mut c = Client::new(&s);
    c.write("GET /lease HTTP/1.1\r\n\r\n");
    std::thread::sleep(MS * 200);
    c.0.get_ref().shutdown(Shutdown::Both).unwrap();
    std::thread::sleep(MS * 200);
    tasks.store(1, SeqCst);
    std::thread::sleep(MS * 200);
    assert!(looks.load(SeqCst) > 0);
    assert_eq!(tasks.load(SeqCst), 1);
    assert!(s.stop(MS * 5000));
}

#[test]
fn a_stop_ends_long_polls_and_lets_work_finish() {
    let (tasks, looks) = <(Arc<AtomicUsize>, Arc<AtomicUsize>)>::default();
    let router = leases(&tasks, &looks).get("/work", |_| {
        std::thread::sleep(MS * 600);
        Ok(Response::text(200, "done"))
    });
    let s = server(quick(), router);
    let addr = s.addr();
    let (mut poll, mut work, mut idle) = (Client::new(&s), Client::new(&s), Client::new(&s));
    poll.write("GET /lease HTTP/1.1\r\n\r\n");
    work.write("GET /work HTTP/1.1\r\n\r\n");
    assert_eq!(idle.get("/nowhere").status, 404);
    std::thread::sleep(MS * 200);
    let began = Instant::now();
    assert!(s.stop(MS * 5000));
    assert!(began.elapsed() < MS * 1500, "{:?}", began.elapsed());
    assert_eq!(poll.read().unwrap().text(), "{\"task\": null}");
    let r = work.read().unwrap();
    assert!(r.text() == "done" && r.head.contains("Connection: close"));
    assert!(idle.closed() && TcpStream::connect_timeout(&addr, MS * 500).is_err());
}

#[test]
fn a_stop_does_not_wait_for_ever() {
    let router = Router::default().get("/work", |_| {
        std::thread::sleep(MS * 3000);
        Ok(Response::text(200, "done"))
    });
    let s = server(quick(), router);
    let mut c = Client::new(&s);
    c.write("GET /work HTTP/1.1\r\n\r\n");
    std::thread::sleep(MS * 100);
    assert!(!s.stop(MS * 300));
}

#[test]
fn files_come_from_the_disk() {
    let dir = std::env::temp_dir().join(format!("jobpipe-bot-files-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let big: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
    std::fs::write(dir.join("cv.pdf"), &big).unwrap();
    std::fs::write(dir.join("cv.tex"), "").unwrap();
    let from = dir.clone();
    let s = server(
        quick(),
        Router::default().get("/f/{name}", move |r| {
            Ok(Response::file(&from.join(r.param("name"))))
        }),
    );
    let mut c = Client::new(&s);
    let r = c.get("/f/cv.pdf");
    assert!(r.body == big && r.head.contains("Content-Type: application/pdf\r\n"));
    assert_eq!(
        (c.get("/f/cv.tex").status, c.get("/f/cv.tex").body.len()),
        (200, 0)
    );
    assert_eq!((c.get("/f/no.pdf").status, c.get("/f/.").status), (404, 404));
    assert!(s.stop(MS * 5000));
    let _ = std::fs::remove_dir_all(dir);
}
