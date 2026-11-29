//! 歌词对齐：官方歌词当文本来源，whisper 的词级时间当时间来源，输出 LRC。
//!
//! 思路来自 syncalong：两边都做同一套归一化，用保序的动态规划做模糊匹配，
//! 每行取最早命中词的时间，没命中的行按相邻行插值。whisper 听错词不影响时间轴。

use std::fs;
use std::path::PathBuf;

use serde_json::{json, Value};

use crate::engine;
use crate::job;
use crate::mdx;
use crate::tools;

/// 低于这个相似度就不算命中，避免把不相干的词硬配成一对。
const MATCH_THRESHOLD: f64 = 0.55;
const GAP_PENALTY: f64 = -0.6;
const UNMATCHED_STEP_MS: u64 = 2000;

struct Args {
    input: PathBuf,
    lyrics: PathBuf,
    output: PathBuf,
    model: String,
    language: String,
    separate: bool,
    coreml: bool,
}

impl Args {
    fn from_value(params: &Value) -> Result<Self, String> {
        let input = req_str(params, "input_path")?;
        let lyrics = req_str(params, "lyrics_path")?;
        let output = opt_str(params, "output_path").unwrap_or_else(|| {
            let mut path = PathBuf::from(&input);
            path.set_extension("aligned.lrc");
            path.display().to_string()
        });
        Ok(Self {
            input: PathBuf::from(input),
            lyrics: PathBuf::from(lyrics),
            output: PathBuf::from(output),
            model: opt_str(params, "model")
                .unwrap_or_else(|| "ggml-large-v3-turbo-q5_0.bin".into()),
            language: opt_str(params, "language").unwrap_or_else(|| "en".into()),
            separate: params.get("separate").and_then(Value::as_bool).unwrap_or(true),
            coreml: params.get("coreml").and_then(Value::as_bool).unwrap_or(true),
        })
    }
}

fn opt_str(value: &Value, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_string)
}

fn req_str(value: &Value, key: &str) -> Result<String, String> {
    opt_str(value, key).ok_or_else(|| format!("缺少 {key}"))
}

/// 只保留字母数字，统一小写；`don't` 与 `dont`、`Runnin'` 与 `running` 因此能对上。
fn normalize(text: &str) -> String {
    text.chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect()
}

fn is_cjk(c: char) -> bool {
    matches!(c as u32, 0x2E80..=0x9FFF | 0xAC00..=0xD7AF | 0xF900..=0xFAFF | 0xFF00..=0xFFEF)
}

/// Levenshtein 相似度，返回 0..=1；自己实现，避免为了几个函数引入新依赖。
fn similarity(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let left: Vec<char> = a.chars().collect();
    let right: Vec<char> = b.chars().collect();
    let mut prev: Vec<usize> = (0..=right.len()).collect();
    let mut cur = vec![0usize; right.len() + 1];
    for (i, lc) in left.iter().enumerate() {
        cur[0] = i + 1;
        for (j, rc) in right.iter().enumerate() {
            let cost = if lc == rc { 0 } else { 1 };
            cur[j + 1] = (prev[j] + cost).min(prev[j + 1] + 1).min(cur[j] + 1);
        }
        std::mem::swap(&mut prev, &mut cur);
    }
    let distance = prev[right.len()] as f64;
    1.0 - distance / left.len().max(right.len()) as f64
}

/// 解析 `[mm:ss.xx]` / `[mm:ss.xxx]`。
fn parse_stamp(tag: &str) -> Option<u64> {
    let (mins, rest) = tag.split_once(':')?;
    let mins: u64 = mins.trim().parse().ok()?;
    let (secs, frac) = rest.split_once('.').unwrap_or((rest, "0"));
    let secs: u64 = secs.trim().parse().ok()?;
    let frac: u64 = match frac.trim().len() {
        0 => 0,
        1 => frac.trim().parse::<u64>().ok()? * 100,
        2 => frac.trim().parse::<u64>().ok()? * 10,
        _ => frac.trim()[..3].parse().ok()?,
    };
    Some(mins * 60000 + secs * 1000 + frac)
}

/// 去掉时间戳与逐词标记，返回（元数据行，歌词行与原始时间）。
fn parse_lyrics(raw: &str, language: &str) -> (Vec<String>, Vec<(String, Option<u64>)>) {
    let mut meta = Vec::new();
    let mut lines: Vec<(String, Option<u64>)> = Vec::new();
    for raw_line in raw.lines() {
        let mut line = raw_line.trim();
        if line.is_empty() {
            continue;
        }
        // [ti:...] / [ar:...] 这类元数据原样保留。
        if line.starts_with('[') {
            if let Some(end) = line.find(']') {
                let tag = &line[1..end];
                if tag.contains(':') && tag.chars().next().is_some_and(|c| c.is_ascii_alphabetic()) {
                    meta.push(line.to_string());
                    continue;
                }
            }
        }
        // 行首可能叠了多个 [mm:ss.xx]，取第一个作为兜底时间。
        let mut original = None;
        while let Some(rest) = line.strip_prefix('[') {
            let Some(end) = rest.find(']') else { break };
            let tag = &rest[..end];
            let stamp_like = tag.contains(':') && tag.chars().any(|c| c.is_ascii_digit());
            if !stamp_like {
                break;
            }
            if original.is_none() {
                original = parse_stamp(tag);
            }
            line = rest[end + 1..].trim_start();
        }
        // 增强 LRC 的 <mm:ss.xx> 逐词标记不参与对齐。
        let mut cleaned = String::with_capacity(line.len());
        let mut in_tag = false;
        for c in line.chars() {
            match c {
                '<' => in_tag = true,
                '>' => in_tag = false,
                _ if !in_tag => cleaned.push(c),
                _ => {}
            }
        }
        let text = cleaned.trim();
        if text.is_empty() {
            continue;
        }
        lines.push((text.to_string(), original));
    }

    // 双语歌词里常有一行原文、一行翻译。非中日韩歌曲把纯 CJK 行去掉，
    // 否则翻译行会参与对齐并被强行插值。
    if !matches!(language, "zh" | "ja" | "ko") {
        let has_latin = lines
            .iter()
            .any(|(line, _)| line.chars().any(|c| c.is_ascii_alphabetic()));
        if has_latin {
            lines.retain(|(line, _)| {
                !(line.chars().any(is_cjk) && !line.chars().any(|c| c.is_ascii_alphabetic()))
            });
        }
    }
    (meta, lines)
}

/// 保序对齐：返回（歌词词序号，转写词序号）的命中列表。
fn align_words(lyric_words: &[String], heard_words: &[String]) -> Vec<(usize, usize)> {
    let n = lyric_words.len();
    let m = heard_words.len();
    if n == 0 || m == 0 {
        return Vec::new();
    }
    let mut score = vec![vec![0.0f64; m + 1]; n + 1];
    let mut back = vec![vec![0u8; m + 1]; n + 1];
    for i in 1..=n {
        score[i][0] = score[i - 1][0] + GAP_PENALTY;
        back[i][0] = 2;
    }
    for j in 1..=m {
        score[0][j] = score[0][j - 1] + GAP_PENALTY;
        back[0][j] = 3;
    }
    for i in 1..=n {
        for j in 1..=m {
            let sim = similarity(&lyric_words[i - 1], &heard_words[j - 1]);
            let diag = if sim >= MATCH_THRESHOLD {
                score[i - 1][j - 1] + sim
            } else {
                f64::NEG_INFINITY
            };
            let up = score[i - 1][j] + GAP_PENALTY;
            let left = score[i][j - 1] + GAP_PENALTY;
            if diag >= up && diag >= left {
                score[i][j] = diag;
                back[i][j] = 1;
            } else if up >= left {
                score[i][j] = up;
                back[i][j] = 2;
            } else {
                score[i][j] = left;
                back[i][j] = 3;
            }
        }
    }

    let mut matches = Vec::new();
    let (mut i, mut j) = (n, m);
    while i > 0 && j > 0 {
        match back[i][j] {
            1 => {
                if similarity(&lyric_words[i - 1], &heard_words[j - 1]) >= MATCH_THRESHOLD {
                    matches.push((i - 1, j - 1));
                }
                i -= 1;
                j -= 1;
            }
            2 => i -= 1,
            _ => j -= 1,
        }
    }
    matches.reverse();
    matches
}

fn format_stamp(ms: u64) -> String {
    let centis = (ms / 10) % 100;
    let secs = (ms / 1000) % 60;
    let mins = ms / 60000;
    format!("[{mins:02}:{secs:02}.{centis:02}]")
}

pub fn run(params: &Value) -> Result<Value, String> {
    let args = Args::from_value(params)?;
    if !args.input.exists() {
        return Err(format!("找不到音频文件: {}", args.input.display()));
    }
    if !args.lyrics.exists() {
        return Err(format!("找不到歌词文件: {}", args.lyrics.display()));
    }

    let raw = fs::read(&args.lyrics).map_err(|e| format!("读取歌词失败: {e}"))?;
    let (meta, lines) = parse_lyrics(&String::from_utf8_lossy(&raw), &args.language);
    if lines.is_empty() {
        return Err("歌词文件里没有可对齐的文本行".into());
    }

    let emit_progress = |p: u32| eprintln!("@@P:{}", p.min(100));
    let emit_log = |line: &str| {
        for part in line.lines().filter(|l| !l.trim().is_empty()) {
            eprintln!("@@L:{}", part);
        }
    };

    // 0-40 人声分离，40-95 词级识别，95-100 对齐与写盘。
    let mut audio_path = args.input.clone();
    if args.separate {
        emit_log("阶段：人声分离");
        audio_path = job::separate(
            &args.input,
            &mut |p| emit_progress(p * 40 / 100),
            &|line| emit_log(line),
        )?;
    }

    let root = job::resources_dir();
    let cli = tools::whisper_cli_path(&root);
    if !cli.exists() {
        return Err(format!("找不到 whisper-cli: {}", cli.display()));
    }
    let model = job::resolve_model(&args.model)?;
    let out_dir = std::env::temp_dir().join("whisper-studio-mcp/output");
    fs::create_dir_all(&out_dir).map_err(|e| e.to_string())?;
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    let prompt: String = lines
        .iter()
        .take(2)
        .map(|(line, _)| line.as_str())
        .collect::<Vec<_>>()
        .join(" ")
        .chars()
        .take(180)
        .collect();
    let threads = (std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(8)
        / 2)
        .max(1);

    emit_log(&format!(
        "阶段：词级识别（模型 {}，歌词 {} 行）",
        args.model,
        lines.len()
    ));
    let opts = engine::Options {
        cli,
        model,
        vad_model: None,
        language: args.language.clone(),
        threads: threads as i32,
        suppress_ns: false,
        vad: false,
        coreml: args.coreml,
        prompt: (!prompt.trim().is_empty()).then_some(prompt),
        no_context: true,
        entropy_thold: 2.8,
        no_fallback: false,
        beam_size: Some(5),
        best_of: None,
        no_speech_thold: None,
        logprob_thold: None,
        word_thold: None,
        max_len: None,
        chunk_ms: 0,
    };
    let heard = engine::word_timestamps(
        &audio_path,
        &out_dir,
        stamp,
        &opts,
        &mut |p| emit_progress(40 + p * 55 / 100),
        &mut |line| emit_log(line),
        &|| false,
    )?;
    let heard: Vec<(String, engine::WordTime)> = heard
        .into_iter()
        .filter_map(|word| {
            let key = normalize(&word.text);
            (!key.is_empty()).then_some((key, word))
        })
        .collect();
    if heard.is_empty() {
        return Err("没有识别到可用于对齐的词".into());
    }
    emit_log(&format!("识别到 {} 个词", heard.len()));

    // 展平成「行号 + 正规化词」，与转写词做保序匹配。
    let mut lyric_tokens: Vec<(usize, String)> = Vec::new();
    for (index, (line, _)) in lines.iter().enumerate() {
        for token in line.split_whitespace() {
            let key = normalize(token);
            if !key.is_empty() {
                lyric_tokens.push((index, key));
            }
        }
    }
    let heard_keys: Vec<String> = heard.iter().map(|(key, _)| key.clone()).collect();
    let lyric_keys: Vec<String> = lyric_tokens.iter().map(|(_, key)| key.clone()).collect();
    let matches = align_words(&lyric_keys, &heard_keys);

    let mut matched: Vec<Option<u64>> = vec![None; lines.len()];
    for (lyric_index, heard_index) in &matches {
        let line_index = lyric_tokens[*lyric_index].0;
        if matched[line_index].is_none() {
            matched[line_index] = Some(heard[*heard_index].1.start_ms);
        }
    }
    let matched_lines = matched.iter().filter(|time| time.is_some()).count();
    emit_log(&format!(
        "对齐命中 {matched_lines}/{} 行（词命中 {}）",
        lines.len(),
        matches.len()
    ));

    // 官方时间与识别时间的整体差值中位数：用来判断官方时间轴有没有整体偏移。
    let mut diffs: Vec<f64> = lines
        .iter()
        .zip(&matched)
        .filter_map(|((_, original), heard)| match (original, heard) {
            (Some(original), Some(heard)) => Some(*heard as f64 - *original as f64),
            _ => None,
        })
        .collect();
    diffs.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let median = if diffs.is_empty() {
        0.0
    } else {
        diffs[diffs.len() / 2]
    };

    let mut times: Vec<Option<u64>> = vec![None; lines.len()];
    for (index, (_, original)) in lines.iter().enumerate() {
        times[index] = match (matched[index], *original) {
            (Some(heard), Some(original)) => {
                // 偏差明显超过整体偏移，说明是副歌重复段配错词，用官方时间兜底。
                let deviation = heard as f64 - original as f64 - median;
                Some(if deviation.abs() > 2500.0 {
                    (original as f64 + median).max(0.0) as u64
                } else {
                    heard
                })
            }
            (Some(heard), None) => Some(heard),
            (None, Some(original)) => Some((original as f64 + median).max(0.0) as u64),
            (None, None) => None,
        };
    }

    // 仍未命中的行按两边最近的已知行线性插值，首尾按固定步长外推。
    for i in 0..times.len() {
        if times[i].is_some() {
            continue;
        }
        let prev = (0..i).rev().find(|index| times[*index].is_some());
        let next = (i + 1..times.len()).find(|index| times[*index].is_some());
        times[i] = match (prev, next) {
            (Some(p), Some(q)) => {
                let start = times[p].unwrap() as f64;
                let end = times[q].unwrap() as f64;
                let step = (end - start) / (q - p) as f64;
                Some((start + step * (i - p) as f64).max(0.0) as u64)
            }
            (Some(p), None) => Some(times[p].unwrap() + UNMATCHED_STEP_MS),
            (None, Some(q)) => Some(
                times[q]
                    .unwrap()
                    .saturating_sub(UNMATCHED_STEP_MS * (q - i) as u64),
            ),
            (None, None) => Some(0),
        };
    }

    let duration_ms = mdx::audio_duration_secs(&args.input)
        .map(|secs| (secs * 1000.0) as u64)
        .unwrap_or(u64::MAX);
    let mut last = 0u64;
    for time in &mut times {
        let value = time.unwrap_or(last).max(last.saturating_add(50));
        let value = if duration_ms == u64::MAX {
            value
        } else {
            value.min(duration_ms.saturating_sub(100))
        };
        *time = Some(value);
        last = value;
    }

    let mut lrc_lines: Vec<String> = meta;
    if !lrc_lines.is_empty() {
        lrc_lines.push(String::new());
    }
    for (index, (line, _)) in lines.iter().enumerate() {
        lrc_lines.push(format!("{}{}", format_stamp(times[index].unwrap()), line));
    }
    let lrc = lrc_lines.join("\n") + "\n";
    if let Some(parent) = args.output.parent() {
        fs::create_dir_all(parent).map_err(|e| format!("创建输出目录失败: {e}"))?;
    }
    fs::write(&args.output, &lrc).map_err(|e| format!("写入 LRC 失败: {e}"))?;
    emit_progress(100);
    emit_log(&format!("已写入 {}", args.output.display()));

    let name = args
        .output
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default();
    let preview: Vec<&str> = lrc_lines
        .iter()
        .filter(|line| line.starts_with('[') && line.contains(']'))
        .take(6)
        .map(String::as_str)
        .collect();
    Ok(json!({
        "path": args.output.display().to_string(),
        "name": name,
        "lines": lines.len(),
        "matched": matched_lines,
        "lrc": lrc,
        "preview": preview.join("\n")
    }))
}
