use std::cell::RefCell;
use std::fs;
use std::io::{ self, Write };
use std::rc::Rc;
use crate::editor::Mode;
use crate::shell::Shell;
use crate::ui::layout::Justify;
use crate::ui::render::Renderer;
use crate::util::ScopeGuard;

struct Capture(Rc<RefCell<Vec<u8>>>);

impl Write for Capture {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(buf);
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> { Ok(()) }
}

fn render(shell: &Shell, size: (u16, u16)) -> Vec<u8> {
    let buf = Rc::new(RefCell::new(Vec::new()));
    let mut renderer = Renderer::new(size, || Capture(Rc::clone(&buf)));
    renderer.render(&shell.editor.ui.table, shell).unwrap();
    buf.borrow().clone()
}

fn path_mode_shell(deep: &std::path::Path, confpath: std::path::PathBuf) -> anyhow::Result<Shell> {
    let mut shell = Shell::new(Some(confpath))?;
    shell.editor.mode = Mode::Path;

    let ui = &mut shell.editor.ui;
    ui.layout[ui.path_selector].hidden = false;
    ui.layout[ui.tail].justify = Justify::Stretch;

    shell.editor.path_selector.set_space(24, false);
    shell.editor.path_selector.cd(deep)?;

    Ok(shell)
}

#[test]
fn test_selection_stays_visible_when_the_path_wraps() -> anyhow::Result<()> {
    use std::hash::{ RandomState, BuildHasher };

    let dir = {
        let rand = RandomState::new().hash_one(0x53);
        std::env::temp_dir().join(format!("sek-{rand}"))
    };
    let dir = ScopeGuard(dir, |dir| {
        let _ = fs::remove_dir_all(dir);
    });

    // a path long enough to wrap onto two rows, with entries enough to scroll
    let mut deep = dir.as_ref().to_path_buf();
    deep.push("y".repeat(120));
    fs::create_dir_all(&deep)?;

    for i in 0..30 {
        fs::write(deep.join(format!("e{i:02}")), "")?;
    }

    let mut shell = path_mode_shell(&deep, dir.as_ref().join("config"))?;

    // the selection walks into the window rows the wrapped path line squeezed out
    for _ in 0..10 {
        shell.editor.path_selector.down();
    }

    let buf = render(&shell, (80, 24));

    // the path line paints the selected name once; the list paints it again
    // while the selection stays visible
    let count = buf.windows(3)
        .filter(|window| *window == b"e10")
        .count();

    assert_eq!(count, 2);

    Ok(())
}
