//! Whether runs of commands that differ only in their numbers tell what
//! another one will use, as in a sweep over seeds. A size that grows with one
//! of the numbers must not be guessed from small runs, so this asks for
//! several that agree, and goes little further than they did.

/// A number in a command's arguments.
#[derive(Debug, PartialEq)]
pub struct Number {
    /// As it was written, since long ones differ in digits that a float drops.
    pub text: String,
    /// Whether it stands by itself, as in `3` or `--seed=3` but not in
    /// `part-3.csv`.
    alone: bool,
}

/// How many different commands must agree.
const COMMANDS: usize = 3;
/// Allows for rounding when numbers are compared.
const PRECISION: f64 = 1e-9;
/// Sizes that differ by less than this share are the same.
const NOISE: f64 = 0.02;

/// Split ARG into its numbers, which go to NUMBERS, and the rest, which is
/// returned with a mark in place of each. Commands with the same rest differ
/// only in their numbers.
pub fn split(arg: &[u8], numbers: &mut Vec<Number>) -> Vec<u8> {
    let digits = |from: usize| {
        let rest = arg.get(from..).unwrap_or_default();
        rest.iter().take_while(|b| b.is_ascii_digit()).count()
    };
    let mut rest = Vec::new();
    let mut at = 0;
    while at < arg.len() {
        let before = at.checked_sub(1).map(|i| arg[i]);
        let first = before.is_none_or(|b| b == b'=' || b.is_ascii_whitespace());
        let mut end = at;
        // A sign, or a point without a digit before it.
        if first && arg[end] == b'-' {
            end += 1;
        }
        if digits(end) == 0 && first && arg.get(end) == Some(&b'.') {
            end += 1;
        }
        if digits(end) == 0 {
            rest.push(arg[at]);
            at += 1;
            continue;
        }
        let pointed = arg[at..end].contains(&b'.');
        end += digits(end);
        if !pointed && arg.get(end) == Some(&b'.') && digits(end + 1) > 0 {
            end += 1 + digits(end + 1);
        }
        if matches!(arg.get(end), Some(b'e' | b'E')) {
            let sign = usize::from(matches!(arg.get(end + 1), Some(b'+' | b'-')));
            if digits(end + 1 + sign) > 0 {
                end += 1 + sign + digits(end + 1 + sign);
            }
        }
        numbers.push(Number {
            text: String::from_utf8_lossy(&arg[at..end]).into_owned(),
            alone: first && arg.get(end).is_none_or(u8::is_ascii_whitespace),
        });
        rest.push(1);
        at = end;
    }
    rest
}

/// The commands seen with the same numbers, and the most that they used.
struct Seen<'a> {
    texts: &'a [String],
    values: Vec<f64>,
    size: u64,
}

fn values<'a>(texts: impl Iterator<Item = &'a String>) -> Option<Vec<f64>> {
    texts
        .map(|text| text.parse().ok().filter(|n: &f64| n.is_finite()))
        .collect()
}

/// Where POINT lies on the line that starts at FROM and reaches THROUGH at 1,
/// if it does.
fn place(from: &[f64], through: &[f64], point: &[f64]) -> Option<f64> {
    let steps = || from.iter().zip(through).map(|(from, to)| to - from);
    // The number that changes most tells best.
    let (i, step) = steps().enumerate().max_by(|(i, a), (j, b)| {
        let relative = |i: usize, step: f64| (step / from[i].abs().max(through[i].abs())).abs();
        let change = |i, step| if step == 0. { 0. } else { relative(i, step) };
        change(*i, *a).total_cmp(&change(*j, *b))
    })?;
    let along = if step == 0. {
        0.
    } else {
        (point[i] - from[i]) / step
    };
    let on = from
        .iter()
        .zip(steps())
        .zip(point)
        .all(|((from, step), n)| {
            let there = from + along * step;
            (there - n).abs() <= PRECISION * from.abs().max(n.abs()).max((along * step).abs())
        });
    on.then_some(along)
}

/// Which of the numbers change in step with each other among POINTS: those
/// with the same group. One that never changes has none. A seed in the name of
/// an output is no second thing that changes.
fn groups(points: &[&[f64]]) -> Vec<Option<usize>> {
    let count = points.first().map_or(0, |point| point.len());
    let column = |i: usize| points.iter().map(move |point| point[i] - points[0][i]);
    let mut groups: Vec<Option<usize>> = Vec::new();
    for i in 0..count {
        let changes = column(i).any(|change| change != 0.);
        let same = (0..i).find(|&j| {
            // Where the other changes most tells the ratio best.
            let widest = column(j)
                .zip(column(i))
                .max_by(|(a, _), (b, _)| a.abs().total_cmp(&b.abs()));
            let Some((a, b)) = widest.filter(|(a, _)| *a != 0.) else {
                return false;
            };
            let mut both = points.iter().zip(column(j).zip(column(i)));
            both.all(|(point, (x, y))| {
                let there = x * (b / a);
                let scale = point[i].abs().max(points[0][i].abs()).max(there.abs());
                (there - y).abs() <= PRECISION * scale
            })
        });
        groups.push(changes.then(|| same.map_or(i, |j| groups[j].unwrap_or(j))));
    }
    groups
}

/// The least and greatest of NUMBERS.
fn range(numbers: impl Iterator<Item = f64>) -> (f64, f64) {
    numbers.fold((f64::MAX, f64::MIN), |(low, high), n| {
        (low.min(n), high.max(n))
    })
}

/// What a run at 0 would use if the sizes in LINE, each with its place, went
/// on changing beyond them as they did. The growth in the nearer half of the
/// line is compared with that in the farther half, and then goes on by the
/// same ratio, which follows even a size that doubles at each step. The line
/// must reach at least half as far as 0 lies from its far end. Changes of
/// SMALL may be chance.
fn continued(line: &[(f64, u64)], small: u64) -> f64 {
    let (least, most) = range(line.iter().map(|(_, size)| *size as f64));
    let (low, high) = range(line.iter().map(|(place, _)| *place));
    if low <= 0. && 0. <= high {
        return most;
    }
    let (near, far) = range(line.iter().map(|(place, _)| place.abs()));
    let half = (far - near) / 2.;
    let farther = |place: f64| place.abs() >= (near + half) * (1. - PRECISION);
    let (_, before) = range(
        line.iter()
            .filter(|(place, _)| farther(*place))
            .map(|(_, size)| *size as f64),
    );
    let growth = most - before;
    let ratio = (growth / (before - least).max(most * NOISE).max(small as f64)).max(1.);
    let steps = (near / half * (1. - PRECISION)).ceil() as i32;
    most + (1..=steps).map(|n| growth * ratio.powi(n)).sum::<f64>()
}

/// What a run at 0 would use at least, going by the runs in LINE next to it.
/// Between two it is no less than both, and beyond them it follows the last
/// two.
fn suggested(line: &[(f64, u64)]) -> f64 {
    let nearest = |past: &dyn Fn(f64) -> bool| {
        line.iter()
            .filter(|(place, _)| past(*place))
            .min_by(|(a, _), (b, _)| a.abs().total_cmp(&b.abs()))
            .map(|(place, size)| (*place, *size as f64))
    };
    if let Some((_, size)) = nearest(&|place| place == 0.) {
        return size;
    }
    let (below, above) = (nearest(&|place| place < 0.), nearest(&|place| place > 0.));
    let (place, size) = match (below, above) {
        (Some((_, a)), Some((_, b))) => return a.min(b),
        (Some(end), None) | (None, Some(end)) => end,
        (None, None) => return 0.,
    };
    match nearest(&|other| other.abs() > place.abs() * (1. + PRECISION)) {
        Some((next, other)) if (size - other).abs() > size.max(other) * NOISE => {
            let slope = (size - other) / (next - place).abs();
            (size + slope * place.abs()).max(0.)
        }
        _ => size,
    }
}

/// The most that a command with NUMBERS will probably use, if RUNS of others
/// tell, each with its numbers and what it used. AGREE says whether a run of
/// the second size would fit what is expected from the first. With a STEEP,
/// that must also hold for what the size grows to beyond the runs, where
/// changes of that much may be chance.
///
/// At least three commands count that lie on one line with this one. So one
/// number can change, or several in step, such as a seed and the name of its
/// output, but a new combination of numbers seen apart tells nothing. This
/// one may lie as far beyond them as they lie apart, but no number may be
/// less than half of the smallest seen or change its sign, as the size may
/// depend on its inverse, and -1 often means something else. One of those
/// that change must stand alone, since files that are merely numbered can
/// hold anything.
///
/// Other runs can contradict that: three methods that are all small tell
/// little about a fourth that already took more on a smaller input. So
/// whatever lines up with this command, or differs from it in one thing, must
/// not suggest that it is larger.
pub fn expect(
    numbers: &[Number],
    runs: &[(Vec<String>, u64)],
    agree: impl Fn(u64, u64) -> bool,
    steep: Option<u64>,
) -> Option<u64> {
    let own = values(numbers.iter().map(|number| &number.text))?;
    let mut seen: Vec<Seen> = Vec::new();
    for (texts, size) in runs {
        if let Some(same) = seen.iter_mut().find(|seen| seen.texts == texts) {
            same.size = same.size.max(*size);
        } else if texts.len() == own.len()
            && let Some(values) = values(texts.iter())
        {
            let size = *size;
            seen.push(Seen {
                texts,
                values,
                size,
            });
        }
    }
    let points: Vec<&[f64]> = std::iter::once(&own)
        .chain(seen.iter().map(|seen| &seen.values))
        .map(Vec::as_slice)
        .collect();
    let groups = groups(&points);
    let mut expected = None;
    let mut others = Vec::new();
    for through in &seen {
        let line: Vec<(f64, &Seen)> = seen
            .iter()
            .filter_map(|seen| Some((place(&own, &through.values, &seen.values)?, seen)))
            .collect();
        let sizes: Vec<_> = line.iter().map(|(place, run)| (*place, run.size)).collect();
        let (low, high) = range(line.iter().map(|(place, _)| *place));
        let reach = (high - low) * (1. + PRECISION);
        let near = low - reach <= 0. && 0. <= high + reach;
        let alike = own.iter().enumerate().all(|(i, n)| {
            let (least, _) = range(line.iter().map(|(_, seen)| seen.values[i].abs()));
            n.abs() >= least / 2. && line.iter().all(|(_, seen)| seen.values[i] * n >= 0.)
        });
        let alone = numbers.iter().enumerate().any(|(i, number)| {
            number.alone && line.iter().any(|(_, seen)| seen.texts[i] != number.text)
        });
        let least = sizes.iter().map(|(_, size)| *size).min()?;
        let most = sizes.iter().map(|(_, size)| *size).max()?;
        let fits = || {
            agree(least, most)
                && steep.is_none_or(|small| agree(most, continued(&sizes, small) as u64))
        };
        if line.len() >= COMMANDS && near && alike && alone && fits() {
            expected = expected.max(Some(most));
            continue;
        }
        let mut changed: Vec<_> = (0..own.len())
            .filter(|&i| through.values[i] != own[i])
            .map(|i| groups[i])
            .collect();
        changed.sort();
        changed.dedup();
        if line.len() > 1 || changed.len() <= 1 {
            others.push(suggested(&sizes) as u64);
        }
    }
    expected.filter(|&most| others.iter().all(|&other| agree(most, other)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn numbers(command: &str) -> (Vec<u8>, Vec<Number>) {
        let mut numbers = Vec::new();
        let rest = command
            .split(' ')
            .map(|arg| split(arg.as_bytes(), &mut numbers))
            .collect::<Vec<_>>()
            .join(&b' ');
        (rest, numbers)
    }

    /// What COMMAND is expected to use after RUNS, if those within a quarter
    /// of each other agree.
    fn expected(command: &str, runs: &[(&str, u64)]) -> Option<u64> {
        let (own, runs) = similar(command, runs);
        expect(
            &own,
            &runs,
            |least, most| most <= least + least / 4,
            Some(0),
        )
    }

    /// The same with memory in MiB, as the scheduler compares it.
    fn memory(command: &str, runs: &[(&str, u64)]) -> Option<u64> {
        let (own, runs) = similar(command, runs);
        expect(
            &own,
            &runs,
            |least, most| most <= least + least / 4 + 128,
            Some(4),
        )
    }

    /// The numbers of COMMAND, and those of RUNS that differ only in them.
    fn similar(command: &str, runs: &[(&str, u64)]) -> (Vec<Number>, Vec<(Vec<String>, u64)>) {
        let (rest, own) = numbers(command);
        let runs: Vec<_> = runs
            .iter()
            .map(|(run, size)| (numbers(run), *size))
            .filter(|((shape, _), _)| *shape == rest)
            .map(|((_, numbers), size)| {
                let texts = numbers.into_iter().map(|number| number.text);
                (texts.collect(), size)
            })
            .collect();
        (own, runs)
    }

    #[test]
    fn numbers_are_found_in_arguments() {
        let found = |arg: &str| {
            let mut numbers = Vec::new();
            let rest = split(arg.as_bytes(), &mut numbers);
            let numbers: Vec<_> = numbers.into_iter().map(|n| (n.text, n.alone)).collect();
            (String::from_utf8(rest).unwrap(), numbers)
        };
        let number = |text: &str, alone| (text.to_owned(), alone);
        for text in [
            "3", "-1000003", "0.25", ".5", "-.5", "1e-3", "2.5E+6", "017",
        ] {
            assert_eq!(found(text), ("\u{1}".into(), vec![number(text, true)]));
            let (rest, numbers) = found(&format!("--x={text}"));
            assert_eq!(
                (rest.as_str(), numbers),
                ("--x=\u{1}", vec![number(text, true)])
            );
        }
        for (arg, rest, numbers) in [
            ("16G", "\u{1}G", vec![number("16", false)]),
            (
                "out/run-3.csv",
                "out/run-\u{1}.csv",
                vec![number("3", false)],
            ),
            (
                "1.2.3",
                "\u{1}.\u{1}",
                vec![number("1.2", false), number("3", false)],
            ),
            (
                "2-5",
                "\u{1}-\u{1}",
                vec![number("2", false), number("5", false)],
            ),
            ("run --n 7 x", "run --n \u{1} x", vec![number("7", true)]),
            ("--seed", "--seed", vec![]),
            ("-", "-", vec![]),
            ("1e", "\u{1}e", vec![number("1", false)]),
        ] {
            assert_eq!(found(arg), (rest.into(), numbers), "{arg}");
        }
    }

    #[test]
    fn a_sweep_is_expected_to_go_on_as_it_began() {
        let seeds = [
            ("sim --seed 1", 90),
            ("sim --seed 2", 100),
            ("sim --seed 3", 95),
        ];
        for seed in [0, 1, 2, 4, 5] {
            let expected = expected(&format!("sim --seed {seed}"), &seeds);
            assert_eq!(expected, (seed > 0).then_some(100), "{seed}");
        }
        // No further than the seeds lie apart, and only the same command.
        for other in [
            "sim --seed 6",
            "sim --seed 2 -v",
            "sim --size 2",
            "sim --seed x",
        ] {
            assert_eq!(expected(other, &seeds), None, "{other}");
        }
        // Repeating a command adds nothing, and two could agree by chance.
        let two = [seeds[0], seeds[1], seeds[1]];
        assert_eq!(expected("sim --seed 3", &two), None);
        // A size that changes with the number tells nothing, unless a run
        // for once used less than another of the same command.
        let sizes = [("sim 100", 10), ("sim 200", 40), ("sim 300", 90)];
        assert_eq!(expected("sim 250", &sizes), None);
        let short = [&seeds[..], &[("sim --seed 3", 1)]].concat();
        assert_eq!(expected("sim --seed 4", &short), Some(100));
        // A smaller step can take more.
        let steps = [("sim 0.1", 5), ("sim 0.05", 5), ("sim 0.02", 5)];
        assert_eq!(expected("sim 0.01", &steps), Some(5));
        assert_eq!(expected("sim 0.001", &steps), None);
        // Digits that a float drops still make different commands.
        let large = [
            "-100000000000000000003",
            "-100000000000000000004",
            "-100000000000000000007",
        ];
        let large = large.map(|n| (format!("sim {n}"), 5));
        let large: Vec<_> = large
            .iter()
            .map(|(run, size)| (run.as_str(), *size))
            .collect();
        assert_eq!(expected("sim -100000000000000000008", &large), Some(5));
        assert_eq!(expected("sim -200000000000000000008", &large), None);
        assert_eq!(expected("sim 1e999", &large), None);
    }

    #[test]
    fn numbers_may_change_together_but_not_in_new_combinations() {
        let runs = [
            ("sim --seed 1 --out r/1.csv", 5),
            ("sim --seed 2 --out r/2.csv", 5),
            ("sim --seed 3 --out r/3.csv", 5),
        ];
        assert_eq!(expected("sim --seed 4 --out r/4.csv", &runs), Some(5));
        assert_eq!(expected("sim --seed 4 --out r/1.csv", &runs), None);
        let ranges = [
            ("sim 0 1000", 5),
            ("sim 1000 2000", 5),
            ("sim 2000 3000", 5),
        ];
        assert_eq!(expected("sim 3000 4000", &ranges), Some(5));
        assert_eq!(expected("sim 0 4000", &ranges), None);
        // Each number was small whenever the other was large.
        let axes = [
            ("sim 1 1", 5),
            ("sim 1 500", 5),
            ("sim 1 1000", 5),
            ("sim 500 1", 5),
            ("sim 1000 1", 5),
        ];
        assert_eq!(expected("sim 1 700", &axes), Some(5));
        assert_eq!(expected("sim 1000 1000", &axes), None);
        // Every row of a grid tells for itself.
        let grid = [
            ("sim 10 1", 5),
            ("sim 10 2", 5),
            ("sim 10 3", 5),
            ("sim 99 1", 80),
            ("sim 99 2", 80),
            ("sim 99 3", 80),
        ];
        assert_eq!(expected("sim 10 4", &grid), Some(5));
        assert_eq!(expected("sim 99 4", &grid), Some(80));
        assert_eq!(expected("sim 50 1", &grid), None);
        // Files that are only numbered can hold anything.
        let files = [("sim in/1", 5), ("sim in/2", 5), ("sim in/3", 5)];
        assert_eq!(expected("sim in/4", &files), None);
    }

    #[test]
    fn growth_that_goes_on_must_still_fit() {
        // These all grow by less than what is allowed to small jobs.
        let qubits = [("sim 18", 34), ("sim 20", 46), ("sim 22", 94)];
        let bits = [("sim 20", 8), ("sim 22", 32), ("sim 24", 128)];
        let hidden = [("sim 18", 44), ("sim 20", 56), ("sim 22", 104)];
        let faint = [("sim 18", 40), ("sim 20", 40), ("sim 22", 56)];
        for (runs, places) in [
            (&qubits, [24, 26]),
            (&bits, [25, 28]),
            (&hidden, [24, 26]),
            (&faint, [25, 26]),
        ] {
            for place in places {
                let command = format!("sim {place}");
                assert_eq!(memory(&command, runs), None, "{command} {runs:?}");
            }
            // Between them the size is known.
            assert_eq!(memory("sim 21", runs), Some(runs[2].1));
        }
        assert_eq!(continued(&[(-8., 34), (-6., 46), (-4., 94)], 4), 1054.);
        let steps = [("sim 0.1", 1), ("sim 0.05", 8), ("sim 0.02", 125)];
        assert_eq!(memory("sim 0.01", &steps), None);
        // Far from them nothing is worth following.
        assert_eq!(memory("sim 1e300", &qubits), None);
        // Slow growth fits, and so does what falls or only varies.
        let squares = [("sim 100", 10), ("sim 200", 40), ("sim 300", 90)];
        assert_eq!(memory("sim 400", &squares), Some(90));
        assert_eq!(memory("sim 500", &squares), None);
        let falling = [("sim 1", 94), ("sim 2", 46), ("sim 3", 34)];
        assert_eq!(memory("sim 5", &falling), Some(94));
        let varying = [("sim 1", 4000), ("sim 2", 4000), ("sim 3", 4070)];
        assert_eq!(memory("sim 5", &varying), Some(4070));
        let small = [("sim 1", 20), ("sim 2", 20), ("sim 3", 26)];
        assert_eq!(memory("sim 5", &small), Some(26));
    }

    #[test]
    fn a_run_that_was_larger_contradicts_smaller_ones() {
        let methods = [("sim 1 400", 40), ("sim 2 400", 40), ("sim 3 400", 40)];
        assert_eq!(memory("sim 4 400", &methods), Some(40));
        let and = |more: &[(&'static str, u64)]| [&methods[..], more].concat();
        for more in [
            &[("sim 4 100", 900), ("sim 4 200", 3000), ("sim 4 300", 7000)][..],
            &[("sim 4 100", 900)],
            &[("sim 4 100", 60), ("sim 4 200", 120)],
            &[("sim 4 300", 900), ("sim 4 500", 5000)],
        ] {
            assert_eq!(memory("sim 4 400", &and(more)), None, "{more:?}");
        }
        // One that was larger only for its larger number does not.
        let falling = and(&[("sim 4 800", 4000), ("sim 4 600", 2000)]);
        assert_eq!(memory("sim 4 400", &falling), Some(40));
        let between = and(&[("sim 4 300", 50), ("sim 4 500", 5000)]);
        assert_eq!(memory("sim 4 400", &between), Some(40));
        let less = and(&[("sim 4 100", 10), ("sim 4 200", 20)]);
        assert_eq!(memory("sim 4 400", &less), Some(40));
        // If they agree among themselves, the larger count.
        let flat = [("sim 4 100", 900), ("sim 4 200", 900), ("sim 4 300", 900)];
        assert_eq!(memory("sim 4 400", &and(&flat)), Some(900));
        // Names that follow the numbers change nothing.
        let named = [
            ("sim 1 400 --out 1/400", 40),
            ("sim 2 400 --out 2/400", 40),
            ("sim 3 400 --out 3/400", 40),
            ("sim 4 100 --out 4/100", 900),
        ];
        assert_eq!(memory("sim 4 400 --out 4/400", &named), None);
        assert_eq!(memory("sim 4 400 --out 4/400", &named[..3]), Some(40));
    }

    #[test]
    fn a_grid_goes_on_row_by_row() {
        // Memory follows the first number only, in steps of any width.
        for rows in [[1000, 2000, 3000, 4000], [10, 100, 1000, 10_000]] {
            let mut runs: Vec<(String, u64)> = Vec::new();
            for seed in 1..=6 {
                for n in rows {
                    let command = format!("sim {n} {seed}");
                    let known: Vec<_> = runs.iter().map(|(run, n)| (run.as_str(), *n)).collect();
                    let expected = memory(&command, &known);
                    assert_eq!(expected, (seed > 3).then_some(n), "{command}");
                    runs.push((command, n));
                }
            }
        }
    }

    #[test]
    fn another_sign_can_mean_something_else() {
        let jobs = [
            ("fit --jobs 2", 5),
            ("fit --jobs 4", 5),
            ("fit --jobs 8", 5),
        ];
        assert_eq!(expected("fit --jobs 6", &jobs), Some(5));
        for count in ["-1", "-4", "0"] {
            assert_eq!(expected(&format!("fit --jobs {count}"), &jobs), None);
        }
        let below = [("fit -3", 5), ("fit -2", 5), ("fit -1", 5)];
        assert_eq!(expected("fit -4", &below), Some(5));
        assert_eq!(expected("fit 1", &below), None);
    }
}
