use linqr::prelude::*;

fn main() {
    let positive = i64::rule(|n| *n > 0);
    let first_two = positive.take(2);
    let _ = first_two.matches(&1);
    let _ = first_two.or(|n| *n == 0);
}
