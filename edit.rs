fn main() {
    let items: Vec<i32> = (0..10).filter(|x| x % 2 == 0).collect();
    items.len()
}
