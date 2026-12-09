//! 突发离线时效：TTL=30 时约 30 秒被发现，而不是 mDNS 默认的 120 秒。
//!
//! 依赖本机 mDNS 多播回环，默认 ignored：
//! `cargo test -p localsync-discovery --test abrupt_offline --offline -- --ignored --nocapture`

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    env,
    io::{BufRead, BufReader, Write},
    process::{Command, Stdio},
    time::{Duration, Instant},
};

use localsync_discovery::{Discovery, SERVICE_TYPE};
use localsync_proto::DeviceId;
use mdns_sd::{ServiceDaemon, ServiceEvent};

#[test]
#[ignore = "被父测试启动的广告进程"]
fn subject_process() {
    if env::var_os("LOCALSYNC_MDNS_SUBJECT").is_none() {
        return;
    }
    let discovery = Discovery::start(DeviceId::from_bytes([0x33; 32]), 47044).unwrap();
    println!("FULLNAME {}", discovery.own_fullname());
    std::io::stdout().flush().unwrap();
    std::thread::sleep(Duration::from_secs(120));
}

#[test]
#[ignore = "依赖本机 mDNS 多播回环，约 35 秒"]
fn abrupt_offline_is_detected_around_the_short_ttl() {
    let mut child = Command::new(env::current_exe().unwrap())
        .args(["--exact", "subject_process", "--ignored", "--nocapture"])
        .env("LOCALSYNC_MDNS_SUBJECT", "1")
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(child.stdout.take().unwrap());
    let mut line = String::new();
    let fullname = loop {
        line.clear();
        assert!(
            reader.read_line(&mut line).unwrap() > 0,
            "子进程未输出 fullname"
        );
        if let Some(rest) = line.trim().strip_prefix("FULLNAME ") {
            break rest.to_owned();
        }
    };

    let observer = ServiceDaemon::new().unwrap();
    let events = observer.browse(SERVICE_TYPE).unwrap();
    let deadline = Instant::now() + Duration::from_secs(15);
    let mut resolved = false;
    while Instant::now() < deadline {
        if let Ok(ServiceEvent::ServiceResolved(info)) =
            events.recv_timeout(Duration::from_millis(200))
            && info.get_fullname() == fullname
        {
            resolved = true;
            break;
        }
    }
    assert!(resolved, "未解析到子进程广告");

    let started = Instant::now();
    child.kill().unwrap();
    let _ = child.wait();

    loop {
        match events.recv_timeout(Duration::from_secs(60)) {
            Ok(ServiceEvent::ServiceRemoved(_, name)) if name == fullname => {
                let elapsed = started.elapsed();
                eprintln!("abrupt offline detected after {elapsed:?}");
                assert!(
                    elapsed < Duration::from_secs(45),
                    "SRV/A TTL=30 应在约 30 秒内过期，实际 {elapsed:?}"
                );
                let _ = observer.shutdown();
                return;
            }
            Ok(_) => {}
            Err(e) => panic!("等待 Removed 超时：{e}"),
        }
    }
}
