struct Point {
    x: i32,
    y: i32,
}

trait Shape {
    fn area(&self) -> i32;
}

impl Point {
    fn area(&self) -> i32 {
        self.x * self.y
    }
}

fn add(a: i32, b: i32) -> i32 {
    a + b
}

fn main() {
    let point = Point { x: 3, y: 4 };
    println!("{}", add(point.area(), 1));
}
