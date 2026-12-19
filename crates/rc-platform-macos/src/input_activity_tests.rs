use std::sync::{Arc, Mutex};

use rc_input::{InputEvent, InputInjector};
use rc_types::Result;

use super::InputActivityInjector;

#[derive(Debug, Clone, PartialEq, Eq)]
enum Op {
    Key(u16, bool),
    Unicode(String),
    ReleaseAll,
}

struct RecordingInjector {
    ops: Arc<Mutex<Vec<Op>>>,
}

impl InputInjector for RecordingInjector {
    fn inject(&mut self, events: &[InputEvent]) -> Result<()> {
        let mut g = self.ops.lock().unwrap();
        for ev in events {
            if let InputEvent::Key {
                scancode, pressed, ..
            } = *ev
            {
                g.push(Op::Key(scancode, pressed));
            }
        }
        Ok(())
    }

    fn set_screen_size(&mut self, _w: u32, _h: u32) {}

    fn inject_unicode_text(&mut self, text: &str) -> Result<()> {
        self.ops.lock().unwrap().push(Op::Unicode(text.to_string()));
        Ok(())
    }

    fn release_all_held(&mut self) -> Result<()> {
        self.ops.lock().unwrap().push(Op::ReleaseAll);
        Ok(())
    }
}

#[test]
fn async_injector_preserves_order_for_unicode_and_release_all_held() {
    let ops = Arc::new(Mutex::new(Vec::new()));
    let mut inj = InputActivityInjector::new(RecordingInjector {
        ops: Arc::clone(&ops),
    });

    inj.inject(&[InputEvent::Key {
        scancode: 0x1E,
        pressed: true,
        modifiers: 0,
    }])
    .unwrap();
    inj.inject_unicode_text("").unwrap();
    inj.inject_unicode_text("你好😀").unwrap();
    inj.release_all_held().unwrap();
    inj.release_all_held().unwrap();
    inj.inject(&[InputEvent::Key {
        scancode: 0x1E,
        pressed: false,
        modifiers: 0,
    }])
    .unwrap();

    // Drop 优雅排空后台线程
    drop(inj);

    let recorded = ops.lock().unwrap().clone();
    assert_eq!(recorded.first(), Some(&Op::Key(0x1E, true)));
    assert_eq!(recorded.get(1), Some(&Op::Unicode("你好😀".to_string())));
    assert!(
        recorded.contains(&Op::ReleaseAll),
        "release_all_held must be forwarded: {recorded:?}"
    );
    assert_eq!(recorded.last(), Some(&Op::Key(0x1E, false)));
    let uni_idx = recorded
        .iter()
        .position(|o| matches!(o, Op::Unicode(_)))
        .unwrap();
    let rel_idx = recorded
        .iter()
        .position(|o| matches!(o, Op::ReleaseAll))
        .unwrap();
    assert!(uni_idx < rel_idx, "Unicode must precede ReleaseAllHeld");
}

#[test]
fn sync_injector_forwards_unicode_and_release_all_held() {
    let ops = Arc::new(Mutex::new(Vec::new()));
    let mut inj = InputActivityInjector::Sync(RecordingInjector {
        ops: Arc::clone(&ops),
    });
    inj.inject_unicode_text("hello 世界").unwrap();
    inj.release_all_held().unwrap();
    assert_eq!(
        *ops.lock().unwrap(),
        vec![Op::Unicode("hello 世界".to_string()), Op::ReleaseAll]
    );
}
