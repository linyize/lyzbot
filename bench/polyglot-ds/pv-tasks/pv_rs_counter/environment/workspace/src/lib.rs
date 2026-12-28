pub struct Counter {
    count: i32,
}

impl Counter {
    pub fn new() -> Self {
        Counter { count: 0 }
    }

    pub fn inc(&mut self) {
        self.count += 1;
    }

    pub fn total(&self) -> i32 {
        self.count
    }
}

pub fn sum_even(nums: &[i32]) -> i32 {
    todo!("sum the even numbers")
}
