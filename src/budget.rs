//! The context budget per call (DESIGN.md topic 5). chars / 4 ~ tokens.
//! Budgets are config: tune them with the eval.

pub struct Budget {
    pub role: usize,
    pub tools: usize,
    pub files: usize,
    pub needs: usize,
    pub total: usize,
}

pub const CODE: Budget = Budget { role: 400, tools: 600, files: 4000, needs: 300, total: 8000 };
pub const SMALL: Budget = Budget { role: 200, tools: 300, files: 1500, needs: 200, total: 3000 };
/// The window keeps the last 4 turns at most.
pub const TURNS: usize = 4;

pub fn tokens(s: &str) -> usize {
    s.chars().count().div_ceil(4)
}

fn sum(v: &[String]) -> usize {
    v.iter().map(|s| tokens(s)).sum()
}

/// The parts of one call. `fit` trims them in place.
pub struct Call<'a> {
    pub role: &'a str,
    pub tools: &'a str,
    pub files: Vec<String>,
    pub needs: &'a str,
    /// Oldest first.
    pub turns: Vec<String>,
}

/// Trim a call to its budget. Fixed parts over their cap are a config error.
/// Over the total: drop the oldest turns, then the last file slices.
/// Returns the turns that left the window, oldest first, for the condenser.
pub fn fit(b: &Budget, c: &mut Call) -> Result<Vec<String>, String> {
    for (name, used, cap) in [("role prompt", tokens(c.role), b.role), ("tool defs", tokens(c.tools), b.tools),
                              ("needs results", tokens(c.needs), b.needs)] {
        if used > cap {
            return Err(format!("{name} is {used} tokens, over its {cap}"));
        }
    }
    while sum(&c.files) > b.files {
        c.files.pop();
    }
    let excess = c.turns.len().saturating_sub(TURNS);
    let mut gone: Vec<String> = c.turns.drain(..excess).collect();
    let fixed = tokens(c.role) + tokens(c.tools) + tokens(c.needs);
    while fixed + sum(&c.files) + sum(&c.turns) > b.total {
        if c.turns.len() > 1 {
            gone.push(c.turns.remove(0));
        } else if c.files.pop().is_none() {
            return Err(format!("the last turn alone is over the {}-token budget", b.total));
        }
    }
    Ok(gone)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(n: usize) -> String {
        "x".repeat(n * 4)
    }

    #[test]
    fn trims_oldest_turns_first_then_file_slices() {
        let b = Budget { role: 10, tools: 10, files: 100, needs: 10, total: 200 };
        let (r, to, ne) = (t(10), t(10), t(10));
        let mut c = Call { role: &r, tools: &to, needs: &ne, files: vec![t(60), t(60)],
                           turns: (1..=6).map(|i| format!("{i}{}", t(20))).collect() };
        let gone = fit(&b, &mut c).unwrap();
        assert_eq!(c.files.len(), 1, "files over their own cap lose the last slice");
        // 6 turns -> 4 kept by count; 30 + 60 + 4*21 = 174 fits.
        assert_eq!(gone.len(), 2);
        assert!(gone[0].starts_with('1') && c.turns[0].starts_with('3'));

        c.turns = vec![t(150)];
        fit(&b, &mut c).unwrap();
        assert!(c.files.is_empty(), "a big last turn pushes out the file slices");
        c.turns = vec![t(500)];
        assert!(fit(&b, &mut c).unwrap_err().contains("last turn alone"));
    }

    #[test]
    fn fixed_parts_over_cap_are_an_error() {
        let big = t(401);
        let mut c = Call { role: &big, tools: "", needs: "", files: vec![], turns: vec![] };
        assert!(fit(&CODE, &mut c).unwrap_err().contains("role prompt is 401 tokens"));
        assert_eq!(tokens("abcde"), 2);
    }
}
