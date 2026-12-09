//! `seam pair`: drives a pairing on the running daemon over its control
//! socket, shows the code, asks the person, and reports the result.

use anyhow::{Context, Result, bail};
use serde_json::{Value, json};
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;

use crate::config::Edge;
use crate::control;

/// `seam pair --cancel`: ends a pairing that is still open.
pub fn cancel() -> Result<()> {
    let mut s = connect()?;
    writeln!(s, r#"{{"id":1,"cmd":"pair_cancel"}}"#)?;
    let reply = read_line(&mut BufReader::new(s))?;
    if reply["ok"] != true {
        bail!("{}", reply["error"].as_str().unwrap_or("the daemon refused"));
    }
    println!("{}", if reply["data"]["was_active"] == true { "Pairing cancelled." } else { "No pairing was open." });
    Ok(())
}

fn connect() -> Result<UnixStream> {
    let path = control::socket_path()?;
    UnixStream::connect(&path)
        .with_context(|| format!("cannot reach the seam daemon at {} (start it with `seam run` first)", path.display()))
}

pub fn run(addr: Option<String>, name: Option<String>, edge: Edge) -> Result<()> {
    let stream = connect()?;
    let mut out = stream.try_clone()?;
    let mut lines = BufReader::new(stream);

    let mut req = json!({ "id": 1, "cmd": "pair_start" });
    if let Some(a) = &addr {
        req["addr"] = json!(a);
        req["edge"] = json!(edge.as_str());
    }
    if let Some(n) = name {
        req["name"] = json!(n);
    }
    writeln!(out, "{req}")?;
    let first = loop {
        let v = read_line(&mut lines)?;
        if v["id"] == 1 {
            break v;
        }
    };
    if first["ok"] != true {
        bail!("{}", first["error"].as_str().unwrap_or("the daemon refused to start pairing"));
    }
    let secs = first["data"]["expires_in"].as_u64().unwrap_or(120);
    match &addr {
        Some(a) => println!("Pairing with {a} ..."),
        None => println!(
            "Pairing window open for {secs} s on port {}. Run `seam pair <this machine's address>` on the other machine.",
            first["data"]["pair_port"]
        ),
    }

    let mut next_id = 2;
    loop {
        let v = read_line(&mut lines)?;
        if v["event"] != "pair" {
            continue; // a reply to something else, or another event
        }
        let d = &v["data"];
        match d["state"].as_str().unwrap_or("") {
            "code" => {
                println!();
                println!("    {}", d["code"].as_str().unwrap_or("??????"));
                println!();
                println!("Other machine: {} ({})", d["peer_name"].as_str().unwrap_or("?"), short(&d["fingerprint"]));
                if let Some(n) = d["saved_as"].as_str() {
                    let again = if d["replaces"] == true { " (replaces the existing entry for this key)" } else { "" };
                    println!("It will be saved as {n}{again}.");
                }
                let yes = ask("Does the other screen show the same code? [y/N] ")?;
                writeln!(out, "{}", json!({ "id": next_id, "cmd": "pair_confirm", "accept": yes }))?;
                next_id += 1;
                if yes {
                    println!("Waiting for the other machine ...");
                }
            }
            "done" => {
                println!(
                    "Paired with {} ({}). The daemon trusts it now; no restart needed.",
                    d["peer_name"].as_str().unwrap_or("?"),
                    short(&d["fingerprint"])
                );
                return Ok(());
            }
            "cancelled" => bail!("pairing cancelled; nothing was saved"),
            "timeout" => bail!("the pairing window closed; nothing was saved"),
            "failed" => bail!("pairing failed: {}; nothing was saved", d["error"].as_str().unwrap_or("unknown error")),
            _ => {}
        }
    }
}

fn read_line(r: &mut impl BufRead) -> Result<Value> {
    let mut line = String::new();
    if r.read_line(&mut line)? == 0 {
        bail!("the daemon closed the connection");
    }
    serde_json::from_str(&line).context("the daemon sent bad JSON")
}

fn short(fp: &Value) -> String {
    fp.as_str().map(|s| s.chars().take(16).collect::<String>()).unwrap_or_default()
}

/// Prompts on stdout and reads one answer from stdin. End of input is a no.
fn ask(prompt: &str) -> Result<bool> {
    print!("{prompt}");
    std::io::stdout().flush()?;
    let mut s = String::new();
    std::io::stdin().read_line(&mut s)?;
    Ok(matches!(s.trim().to_ascii_lowercase().as_str(), "y" | "yes"))
}
