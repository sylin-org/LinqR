//! Whole-value wildcard matching. Both levels use the same bounded-memory
//! matcher. On mismatch only the most recent wildcard needs to absorb more input.
pub(crate) fn matches(value: &str, pattern: &str, separator: Option<char>) -> bool {
    fn component(value: &str, pattern: &str) -> bool {
        accepts(value.chars(), pattern.chars(), '*', |c, p| {
            p == '?' || c == p
        })
    }
    match separator {
        Some(sep) => accepts(value.split(sep), pattern.split(sep), "**", component),
        None => component(value, pattern),
    }
}

fn accepts<I, P, T>(mut input: I, mut pattern: P, star: T, equal: impl Fn(T, T) -> bool) -> bool
where
    I: Iterator<Item = T> + Clone,
    P: Iterator<Item = T> + Clone,
    T: Copy + Eq,
{
    let mut retry: Option<(I, P)> = None;
    loop {
        match pattern.next() {
            Some(p) if p == star => retry = Some((input.clone(), pattern.clone())),
            Some(p) if input.next().is_some_and(|v| equal(v, p)) => continue,
            None if input.next().is_none() => return true,
            _ => {
                let Some((tail, suffix)) = &mut retry else {
                    return false;
                };
                if tail.next().is_none() {
                    return false;
                }
                input = tail.clone();
                pattern = suffix.clone();
            }
        }
    }
}
