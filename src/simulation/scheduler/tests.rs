use super::*;

#[test]
fn all_tasks_execute() {
    let mut s = SimulatedScheduler::new(0);
    let mut results = s.run_tasks(vec![
        Box::new(|| 1_u32),
        Box::new(|| 2_u32),
        Box::new(|| 3_u32),
    ]);
    results.sort_unstable();
    assert_eq!(results, vec![1, 2, 3]);
}

#[test]
fn empty_task_list() {
    let mut s = SimulatedScheduler::new(0);
    let r: Vec<i32> = s.run_tasks(vec![]);
    assert!(r.is_empty());
}

#[test]
fn same_seed_same_order() {
    let make_tasks = || -> Vec<Box<dyn FnOnce() -> usize>> {
        vec![Box::new(|| 10), Box::new(|| 20), Box::new(|| 30)]
    };
    let mut a = SimulatedScheduler::new(7);
    let mut b = SimulatedScheduler::new(7);
    assert_eq!(a.run_tasks(make_tasks()), b.run_tasks(make_tasks()));
}
