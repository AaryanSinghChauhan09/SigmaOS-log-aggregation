#![forbid(unsafe_code)]
// SPDX-License-Identifier: GPL-3.0-or-later
//! sigmaos-logs — journal log aggregation and statistics.
//!
//! Usage:
//!   sigmaos-logs stats [journalctl args...]
//!   sigmaos-logs errors [journalctl args...]
//!   sigmaos-logs units [journalctl args...]
//!   sigmaos-logs tail [--limit N] [journalctl args...]
//!
//! Extra args are passed to journalctl, e.g. `-k`, `-u sshd`,
//! `--since "1 hour ago"`, `-p err`. Env SIGMAOS_JOURNALCTL overrides
//! the binary.

use log_aggregation as lib;
use std::process::ExitCode;

fn usage() -> ! {
    eprintln!("usage: sigmaos-logs <stats|errors|units|tail> [journalctl args...]");
    std::process::exit(2);
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        usage();
    }
    let cmd = args[1].as_str();
    // Everything after the subcommand goes to journalctl, except our
    // own --limit for tail.
    let mut limit = 20usize;
    let mut jc_args: Vec<String> = Vec::new();
    let mut i = 2;
    while i < args.len() {
        if args[i] == "--limit" && i + 1 < args.len() {
            limit = args[i + 1].parse().unwrap_or(20);
            i += 2;
        } else {
            jc_args.push(args[i].clone());
            i += 1;
        }
    }
    let jc_refs: Vec<&str> = jc_args.iter().map(|s| s.as_str()).collect();

    let entries = match lib::collect(&jc_refs) {
        Ok(e) => e,
        Err(e) => {
            eprintln!("sigmaos-logs: {e}");
            return ExitCode::FAILURE;
        }
    };
    let stats = lib::stats(&entries);

    match cmd {
        "stats" => {
            println!("entries: {}", stats.total);
            println!("errors (priority<=err): {}", stats.errors);
            println!("\npriority histogram:");
            for (p, n) in &stats.by_priority {
                println!("  {:<8} {}", p.label(), n);
            }
            println!("\ntop units:");
            let mut units: Vec<_> = stats.by_unit.iter().collect();
            units.sort_by_key(|e| std::cmp::Reverse(*e.1));
            for (u, n) in units.iter().take(10) {
                println!("  {n:>7}  {u}");
            }
        }
        "errors" => {
            let mut shown = 0;
            for e in entries.iter().rev() {
                if e.priority.is_some_and(|p| p <= lib::Priority::Error) {
                    println!(
                        "{} {}: {}",
                        lib::fmt_timestamp(&e.timestamp),
                        e.unit.as_deref().unwrap_or("-"),
                        e.message
                    );
                    shown += 1;
                    if shown >= limit {
                        break;
                    }
                }
            }
            eprintln!("{shown} error-level entries (limit {limit})");
        }
        "units" => {
            let mut units: Vec<_> = stats.by_unit.iter().collect();
            units.sort_by_key(|e| std::cmp::Reverse(*e.1));
            for (u, n) in units {
                println!("{n:>8}  {u}");
            }
        }
        "tail" => {
            for e in entries.iter().rev().take(limit) {
                println!(
                    "{} {}: {}",
                    lib::fmt_timestamp(&e.timestamp),
                    e.unit.as_deref().unwrap_or("-"),
                    e.message
                );
            }
        }
        _ => usage(),
    }
    ExitCode::SUCCESS
}
