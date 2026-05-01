use anyhow::{Context, Result};
use std::{collections::VecDeque, fs::File, io::BufRead, io::BufReader, path::Path};

pub fn tail(path: &Path, n: usize) -> Result<String> {
    let n = if n == 0 { 200 } else { n };
    let f = File::open(path).with_context(|| format!("open log: {}", path.display()))?;
    let rd = BufReader::new(f);
    let mut q: VecDeque<String> = VecDeque::new();
    for line in rd.lines() {
        let line = line?;
        q.push_back(line);
        while q.len() > n {
            q.pop_front();
        }
    }
    Ok(q.into_iter().map(|l| l + "\n").collect())
}
