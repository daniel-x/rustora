// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (c) The rustora authors. Ported from OpenRA, Copyright (c) The OpenRA Developers and Contributors.

//! The benchmark of `--bench-ticks`: once a game or replay runs, the client plays that many world ticks as fast as
//! possible without vsync, prints one `BENCH` line and quits. With `--bench-realtime` the world ticks at its own
//! timestep with the vsync setting of the user, as in a game, and the client also prints one `BENCHSEC` line per
//! second, which splits the busy time of the simulation thread into the world ticks with their orders, the frame
//! builds and the rest. `Graphics.FrameSkip` decides whether the
//! simulation waits for its frames or skips building and merging them. The line counts the world ticks whose frame
//! was not built, the frames that were merged into newer ones, the frames that were not drawn by their reason, and those whose report had not come back when the run ended.

use std::time::Duration;
use web_time::Instant;

use crate::frames::{Presented, Skip};

/// The measurement of a benchmark, started at the first world tick after the world began to run.
pub struct Bench {
    ticks: i32,
    /// Prints a `BENCHSEC` line per second.
    realtime: bool,
    run: Option<Run>,
    /// The world tick of the previous logic tick.
    world_tick: Option<i32>,
    /// The last logic tick advanced the world.
    advanced: bool,
}

struct Run {
    start_tick: i32,
    start: Instant,
    start_cpu: Option<f64>,
    /// The idle time of the simulation thread when the run started.
    start_idle: Duration,
    built: u64,
    drawn: u64,
    /// The world ticks whose frame was not built.
    unbuilt: u64,
    /// The frames that a newer frame replaced in the queue.
    merged: u64,
    /// The frames that were not drawn, by [`crate::frames::Skip`] in its declaration order.
    skipped: [u64; 3],
    build: Duration,
    execute: Duration,
    present: Duration,
    main_busy: Duration,
    /// The state at the last `BENCHSEC` line.
    second: Second,
}

/// The counters at the start of a `BENCHSEC` second.
struct Second {
    start: Instant,
    tick: i32,
    idle: Duration,
    world_busy: Duration,
    build: Duration,
    built: u64,
    drawn: u64,
    unbuilt: u64,
    merged: u64,
}

impl Bench {
    pub fn new(ticks: i32, realtime: bool) -> Bench {
        Bench {
            ticks,
            realtime,
            run: None,
            world_tick: None,
            advanced: false,
        }
    }

    /// Starts the measurement at the first `world_tick` and prints the result once `ticks` world ticks passed.
    /// `idle` is the time that the simulation thread waited so far. Returns true when the benchmark is over.
    /// `world_busy` is the time that the world ticks took so far, `speed` describes the game speed state.
    pub fn after_logic_tick(
        &mut self,
        world_tick: Option<i32>,
        idle: Duration,
        world_busy: Duration,
        speed: impl FnOnce() -> String,
    ) -> bool {
        self.advanced = world_tick != self.world_tick;
        self.world_tick = world_tick;
        let Some(tick) = world_tick else { return false };
        let Some(run) = &self.run else {
            self.run = Some(Run {
                start_tick: tick,
                start: Instant::now(),
                start_cpu: process_cpu_seconds(),
                start_idle: idle,
                built: 0,
                drawn: 0,
                unbuilt: 0,
                merged: 0,
                skipped: [0; 3],
                build: Duration::ZERO,
                execute: Duration::ZERO,
                present: Duration::ZERO,
                main_busy: Duration::ZERO,
                second: Second {
                    start: Instant::now(),
                    tick,
                    idle,
                    world_busy,
                    build: Duration::ZERO,
                    built: 0,
                    drawn: 0,
                    unbuilt: 0,
                    merged: 0,
                },
            });
            return false;
        };
        if self.realtime && run.second.start.elapsed() >= Duration::from_secs(1) {
            self.print_second(tick, idle, world_busy, &speed());
        }
        let Some(run) = &self.run else { return false };
        let ticks = tick - run.start_tick;
        if ticks < self.ticks {
            return false;
        }
        let wall = run.start.elapsed();
        let cpu = match (process_cpu_seconds(), run.start_cpu) {
            (Some(now), Some(start)) => format!(" cpu {:.1} s", now - start),
            _ => String::new(),
        };
        let ms = |d: Duration, n: u64| d.as_secs_f64() * 1000.0 / n.max(1) as f64;
        let sim_busy = wall.saturating_sub(idle - run.start_idle);
        let ticks = ticks.max(1) as u64;
        println!(
            "BENCH ticks {ticks} from {} wall {:.1} s{cpu} frames {} drawn {} fps {:.1} build {:.2} ms/frame execute {:.2} \
             ms/drawn present {:.2} ms/drawn busy sim {:.2} ms/tick main {:.2} ms/tick unbuilt {} merged {} skipped no-texture {} \
             stalled {} hidden {} unreported {}",
            run.start_tick,
            wall.as_secs_f64(),
            run.built,
            run.drawn,
            run.drawn as f64 / wall.as_secs_f64(),
            ms(run.build, run.built),
            ms(run.execute, run.drawn),
            ms(run.present, run.drawn),
            ms(sim_busy, ticks),
            ms(run.main_busy, ticks),
            run.unbuilt,
            run.merged,
            run.skipped[0],
            run.skipped[1],
            run.skipped[2],
            run.built.saturating_sub(run.merged + run.drawn + run.skipped.iter().sum::<u64>()),
        );
        true
    }

    /// Prints the `BENCHSEC` line of the second that ends now at world tick `tick`.
    fn print_second(&mut self, tick: i32, idle: Duration, world_busy: Duration, speed: &str) {
        let Some(run) = &mut self.run else { return };
        let s = &run.second;
        let wall = s.start.elapsed();
        let ticks = (tick - s.tick).max(1);
        let per_tick = |d: Duration| d.as_secs_f64() * 1000.0 / ticks as f64;
        let sim_busy = wall.saturating_sub(idle.saturating_sub(s.idle));
        let world = world_busy.saturating_sub(s.world_busy);
        let build = run.build.saturating_sub(s.build);
        println!(
            "BENCHSEC tick {tick} wall {:.2} s ticks {} built {} drawn {} unbuilt {} merged {} busy sim {:.2} ms/tick \
             world {:.2} build {:.2} other {:.2} {speed}",
            wall.as_secs_f64(),
            tick - s.tick,
            run.built - s.built,
            run.drawn - s.drawn,
            run.unbuilt - s.unbuilt,
            run.merged - s.merged,
            per_tick(sim_busy),
            per_tick(world),
            per_tick(build),
            per_tick(sim_busy.saturating_sub(world + build)),
        );
        run.second = Second {
            start: Instant::now(),
            tick,
            idle,
            world_busy,
            build: run.build,
            built: run.built,
            drawn: run.drawn,
            unbuilt: run.unbuilt,
            merged: run.merged,
        };
    }

    /// Counts a frame that the simulation thread built in `build`.
    pub fn built(&mut self, build: Duration) {
        if let Some(run) = &mut self.run {
            run.built += 1;
            run.build += build;
        }
    }

    /// Counts a frame that a newer frame replaced in the queue.
    pub fn merged(&mut self) {
        if let Some(run) = &mut self.run {
            run.merged += 1;
        }
    }

    /// Counts a logic tick whose frame was not built, if it advanced the world.
    pub fn skipped_build(&mut self) {
        if let Some(run) = &mut self.run
            && self.advanced
        {
            run.unbuilt += 1;
        }
    }

    /// Counts the report of the main thread on a frame. The execute time includes the uploads of skipped frames.
    pub fn presented(&mut self, report: &Presented) {
        if let Some(run) = &mut self.run {
            match report.skipped {
                None => run.drawn += 1,
                Some(Skip::NoDraws) => {}
                Some(skip) => run.skipped[skip as usize] += 1,
            }
            run.execute += report.execute;
            run.present += report.present;
            run.main_busy += report.main_busy;
        }
    }
}

/// The user plus system time of the process in seconds, from `/proc/self/stat` in clock ticks of 1/100 s.
fn process_cpu_seconds() -> Option<f64> {
    let stat = rustora_core::disk::read_to_string("/proc/self/stat").ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    let fields: Vec<&str> = rest.split_whitespace().collect();
    let user: f64 = fields.get(11)?.parse().ok()?;
    let system: f64 = fields.get(12)?.parse().ok()?;
    Some((user + system) / 100.0)
}
