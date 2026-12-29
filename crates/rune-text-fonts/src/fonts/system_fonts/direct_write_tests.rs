//! Thread-local DirectWrite collection rest and lazy repopulation tests (Windows).

use super::{DW_SLOT, family_files, rest};

#[test]
fn installed_custom_faces_follow_weight_and_style() {
    let name = "Maple Mono NF CN";
    let files = family_files(&[name]);
    if files.len() != 16 { return; }
    let regular = super::default_face_path_and_index(name).unwrap().0;
    assert_eq!(super::super::initial_files(name), vec![regular.clone()]);
    let bold = super::matching_face(name, 700, false).unwrap().0;
    let italic = super::matching_face(name, 400, true).unwrap().0;
    assert_ne!(regular, bold);
    assert_ne!(regular, italic);
    assert_ne!(italic, bold);
    for (path, weight, italic) in [(regular, 400., false), (bold, 700., false), (italic, 400., true)] {
        let blob = super::super::mmap::load_file(&path).unwrap();
        let faces = crate::fonts::collection::scan::probe_faces_meta(blob.data()).unwrap();
        assert_eq!(faces[0].3.value(), weight);
        assert_eq!(faces[0].2 == crate::fonts::locale::FontStyle::Italic, italic);
    }
}

#[test]
fn rest_releases_thread_local_direct_write_slot_and_repopulates_lazily() {
    let _rest_lock = crate::fonts::system_fonts::lock_rest_tests();
    std::thread::spawn(|| {
        // Fresh thread starts uninitialized; rest() must not eagerly initialize DirectWrite.
        assert!(DW_SLOT.with(|cell| cell.borrow().is_none()));
        rest();
        assert!(DW_SLOT.with(|cell| cell.borrow().is_none()));

        // Unavailable sentinel (`Some(None)`) is preserved across rest().
        DW_SLOT.with(|cell| *cell.borrow_mut() = Some(None));
        rest();
        assert!(DW_SLOT.with(|cell| matches!(*cell.borrow(), Some(None))));
        DW_SLOT.with(|cell| *cell.borrow_mut() = None);

        let first = family_files(&["Segoe UI", "Arial"]);
        let initialized = DW_SLOT.with(|cell| matches!(*cell.borrow(), Some(Some(_))));

        // Re-entrant rest() while the slot is borrowed skips without panicking.
        DW_SLOT.with(|cell| {
            let guard = cell.borrow();
            rest();
            assert_eq!(matches!(*guard, Some(Some(_))), initialized);
        });

        crate::fonts::system_fonts::rest_platform();
        if initialized {
            assert!(DW_SLOT.with(|cell| cell.borrow().is_none()));
        }
        rest();

        let second = family_files(&["Segoe UI", "Arial"]);
        assert_eq!(second, first);
        assert_eq!(DW_SLOT.with(|cell| matches!(*cell.borrow(), Some(Some(_)))), initialized);
        rest();
    })
    .join()
    .expect("direct_write rest test thread must not panic");
}

#[test]
fn rest_is_thread_local_and_isolates_worker_thread_teardown() {
    let _rest_lock = crate::fonts::system_fonts::lock_rest_tests();
    std::thread::spawn(|| {
        assert!(DW_SLOT.with(|cell| cell.borrow().is_none()));
        let ui_files = family_files(&["Segoe UI", "Arial"]);
        let ui_initialized = DW_SLOT.with(|cell| matches!(*cell.borrow(), Some(Some(_))));

        // A short-lived fallback worker initializes its own slot, calls rest(), repopulates, and
        // exits (mirroring `worker::OnDemandWorker` draining its queue) without clearing this slot.
        let expected_files = ui_files.clone();
        std::thread::spawn(move || {
            assert!(DW_SLOT.with(|cell| cell.borrow().is_none()));
            assert_eq!(family_files(&["Segoe UI", "Arial"]), expected_files);
            let worker_initialized = DW_SLOT.with(|cell| matches!(*cell.borrow(), Some(Some(_))));
            rest();
            if worker_initialized {
                assert!(DW_SLOT.with(|cell| cell.borrow().is_none()));
            }
            assert_eq!(family_files(&["Segoe UI", "Arial"]), expected_files);
            assert_eq!(DW_SLOT.with(|cell| matches!(*cell.borrow(), Some(Some(_)))), worker_initialized);
        })
        .join()
        .expect("direct_write worker thread must exit cleanly");

        // Worker rest() and exit must leave the UI thread's slot untouched.
        assert_eq!(DW_SLOT.with(|cell| matches!(*cell.borrow(), Some(Some(_)))), ui_initialized);

        // UI-thread rest_platform() clears only the calling thread's slot cleanly after worker exit.
        crate::fonts::system_fonts::rest_platform();
        if ui_initialized {
            assert!(DW_SLOT.with(|cell| cell.borrow().is_none()));
        }
        assert_eq!(family_files(&["Segoe UI", "Arial"]), ui_files);
        rest();
    })
    .join()
    .expect("direct_write UI thread must not panic");
}
