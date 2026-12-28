use counter::{sum_even, Counter};

#[test]
fn sum_even_empty() {
    assert_eq!(sum_even(&[]), 0);
}

#[test]
fn sum_even_basic() {
    assert_eq!(sum_even(&[1, 2, 3, 4, 5]), 6);
}

#[test]
fn sum_even_negatives() {
    assert_eq!(sum_even(&[-2, 3, -4]), -6);
}

#[test]
fn counter_works() {
    let mut c = Counter::new();
    c.inc();
    c.inc();
    assert_eq!(c.total(), 2);
}
