use salsa::{Database, Setter};

use crate::Knobs;
use crate::sync::thread;

#[salsa::input]
struct File {
    #[returns(ref)]
    text: String,
}

#[salsa::tracked(returns(ref))]
fn byte_len(db: &dyn Database, file: File) -> usize {
    file.text(db).len()
}

#[salsa::tracked(returns(copy))]
fn line_count(db: &dyn Database, file: File) -> usize {
    file.text(db).lines().count()
}

#[test_log::test]
fn promotion_preserves_a_concurrent_replacement() {
    let race = || {
        let mut db = Knobs::default();
        let file = File::new(&db, "a".to_owned());
        assert_eq!(*byte_len(&db, file), 1);
        file.set_text(&mut db).to("a\nb".to_owned());

        // Insert the first line count while replacing the cached byte length.
        let other = db.clone();
        let lines = thread::spawn(move || line_count(&other, file));
        let len = byte_len(&db, file);

        assert_eq!(lines.join().unwrap(), 2);
        assert_eq!(*len, 3);
        // Recomputing a lost memo would give the same value at a different address.
        assert!(std::ptr::eq(len, byte_len(&db, file)));
    };

    // Random scheduling often switches writers between the load and compare-exchange.
    #[cfg(feature = "shuttle")]
    {
        shuttle::check_uncontrolled_nondeterminism(race, 1);
        shuttle::check_random(race, 500);
    }
    #[cfg(not(feature = "shuttle"))]
    race();
}
