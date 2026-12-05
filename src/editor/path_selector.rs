use std::mem;
use std::ops::Range;
use std::ffi::OsStr;
use std::borrow::Cow;
use std::path::{ PathBuf, Path };
use std::cmp::{ self, Ordering };
use std::fs::{ self, ReadDir, DirEntry };
use icu_collator::Collator;
use crate::util::path::{ file_name_cmp };
use crate::util::is_contains;


const MAX_ENTRY_CAP: usize = 1024;

#[derive(Debug)]
pub struct PathSelector {
    collator: Collator,
    space: usize,
    path: PathBuf,
    filter: Filter,
    selection: Vec<PathBuf>,
    pub search: String,
    pub parent: List,
    pub current: List,
    pub children: List
}

#[derive(Debug)]
struct Filter {
    glob: Option<glob::Pattern>,
    hidden_file: bool,
    case_sensitive: bool
}

#[derive(Default, Debug)]
pub struct List {
    window: Range<usize>,
    cur: usize,
    queue: Vec<Entry>,
    readdir: Option<ReadDir>,
    error: Option<(PathBuf, String)>
}

#[derive(Debug)]
pub struct Entry {
    entry: DirEntry,
    ty: EntryType
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Clone, Copy, Debug)]
pub enum EntryType {
    Dir,
    File,
    Other
}

impl PathSelector {
    pub fn new() -> anyhow::Result<PathSelector> {
        let mut prefs = icu_collator::CollatorPreferences::default();
        prefs.numeric_ordering =
            Some(icu_collator::preferences::CollationNumericOrdering::True);
        let collator = Collator::try_new(prefs, Default::default())?;
        
        Ok(PathSelector {
            collator: collator.static_to_owned(),
            space: 0,
            path: PathBuf::new(),
            filter: Filter::default(),
            selection: Vec::new(),
            search: String::new(),
            parent: List::default(),
            current: List::default(),
            children: List::default()
        })
    }

    pub fn set_space(&mut self, space: usize, fullscreen: bool) {
        self.space = if fullscreen {
            space.saturating_sub(3)
        } else {
            space.saturating_sub(3).div_ceil(2)
        };

        self.parent.update_window(self.space);
        self.current.update_window(self.space);
        self.children.update_window(self.space);
    }

    pub fn set_glob(&mut self, glob: Option<glob::Pattern>) {
        self.filter.glob = glob;
    }

    pub fn set_hidden_file(&mut self, flag: bool) {
        self.filter.hidden_file = flag;
    }

    pub fn toggle_hidden_file(&mut self) {
        self.filter.hidden_file = !self.filter.hidden_file;
    }

    pub fn toggle_case_sensitive(&mut self) {
        self.filter.case_sensitive = !self.filter.case_sensitive;
    }

    pub fn toggle_selection(&mut self) {
        let Some(path) = self.current.queue.get(self.current.cur)
            .map(|entry| entry.path())
        else { return };

        match self.selection.iter().position(|x| x == &path) {
            Some(i) => { self.selection.remove(i); },
            None => self.selection.push(path),
        }
    }

    pub fn has_selection(&self) -> bool {
        !self.selection.is_empty()
    }

    pub fn selection(&self) -> &[PathBuf] {
        &self.selection
    }

    pub fn is_selected(&self, entry: &Entry) -> bool {
        self.selection.iter()
            .any(|path| path.as_path() == entry.path().as_path())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn selected(&self) -> Option<PathBuf> {
        self.current.queue.get(self.current.cur).map(|entry| entry.path())
    }

    pub fn selected_name(&self) -> Option<Cow<'_, OsStr>> {
        self.current.queue.get(self.current.cur)
            .map(|entry| entry.name())
    }

    pub fn clear(&mut self) {
        self.path.clear();
        self.filter = Filter::default();
        self.selection.clear();
        self.parent.clear();
        self.current.clear();
        self.children.clear();
    }

    pub fn cd(&mut self, path: &Path) -> anyhow::Result<()> {
        if path == Path::new(".") {
            self.reload();
            return Ok(());
        }

        self.path = self.path.join(path).canonicalize()?;
        self.selection.clear();

        self.update_parent();
        self.current.cd(&self.collator, &self.path, None, &self.filter, true, self.space);
        self.update_children();

        Ok(())
    }

    pub fn refresh(&mut self) {
        self.selection.clear();
        self.update_parent();
        self.reload();
    }

    fn reload(&mut self) {
        let lookup = self.current.get().map(|entry| entry.name().into_owned());

        self.current.cd(
            &self.collator,
            &self.path,
            lookup.as_deref(),
            &self.filter,
            true,
            self.space
        );

        self.update_children();
    }

    pub fn up(&mut self) {
        if let Some(cur) = self.current.cur.checked_sub(1) {
            self.current.cur = cur;

            if !self.current.window.contains(&cur)
                && let Some(start) = self.current.window.start.checked_sub(1)
            {
                self.current.window.start = start;
                self.current.window.end = self.current.window.end.saturating_sub(1);
            }

            self.update_children();
        }
    }

    pub fn down(&mut self) {
        let cur = cmp::min(self.current.cur + 1, self.current.queue.len().saturating_sub(1));
        if self.current.cur != cur {
            self.current.cur = cur;

            if !self.current.window.contains(&cur) {
                self.current.window.start += 1;
                self.current.window.end += 1;
            }

            self.update_children();
        }
    }

    pub fn left(&mut self) {
        if !self.path.pop() {
            return;
        }

        mem::swap(&mut self.current, &mut self.children);
        mem::swap(&mut self.parent, &mut self.current);

        self.current.fill(&self.path, &self.collator, &self.filter);
        self.update_parent();
    }

    pub fn right(&mut self) {
        let Some(dir) = self.current.queue.get(self.current.cur)
            .filter(|dir| dir.ty == EntryType::Dir)
            .map(|dir| dir.path())
        else { return };

        if self.children.readdir.is_none() {
            self.children.cd(&self.collator, &dir, None, &self.filter, true, self.space);
        }

        self.path.push(&dir);

        mem::swap(&mut self.parent, &mut self.current);
        mem::swap(&mut self.current, &mut self.children);

        self.current.fill(&self.path, &self.collator, &self.filter);
        self.update_children();
    }

    pub fn search_up(&mut self) {
        if !self.search.is_empty()
            && self.current.search_up(&self.search, self.filter.case_sensitive)
        {
            self.update_children();
        }
    }

    pub fn search_down(&mut self) {
        if !self.search.is_empty()
            && self.current.search_down(&self.search, self.filter.case_sensitive)
        {
            self.update_children();
        }
    }

    pub fn move_top(&mut self) {
        if self.current.move_top() {
            self.update_children();
        }
    }

    pub fn move_bottom(&mut self) {
        if self.current.move_bottom() {
            self.update_children();
        }
    }

    pub fn update_children(&mut self) {
        if let Some(dir) = self.current.queue.get(self.current.cur)
            .filter(|dir| dir.ty == EntryType::Dir)
            .map(|dir| dir.path())
        {
            self.children.cd(
                &self.collator,
                &dir,
                None,
                &self.filter,
                false,
                self.space
            );
        } else {
            self.children.clear();
        }
    }

    fn update_parent(&mut self) {
        if let Some(parent) = self.path.parent() {
            self.parent.cd(
                &self.collator,
                parent,
                self.path.file_name(),
                &self.filter,
                false,
                self.space
            );
        } else {
            self.parent.clear();
        }
    }

    pub fn failed(&self) -> Option<&Path> {
        self.children.error()
            .or_else(|| self.current.error())
            .map(|(path, _)| path)
    }
}

impl Default for Filter {
    fn default() -> Filter {
        Filter {
            glob: None,
            hidden_file: true,
            case_sensitive: false
        }
    }
}

impl Filter {
    fn matches(&self, entry: &DirEntry) -> bool {
        if let Some(glob) = self.glob.as_ref() {
            let name = entry.file_name();
            let name = Path::new(&name);

            glob.matches_path_with(name, glob::MatchOptions {
                case_sensitive: self.case_sensitive,
                require_literal_separator: true,
                require_literal_leading_dot: self.hidden_file
            })
        } else if self.hidden_file {
            #[cfg(unix)] {
                use bstr::ByteSlice;

                let name = entry.file_name();
                !name.as_encoded_bytes().starts_with_str(".")
            }

            #[cfg(windows)] {
                use std::os::windows::fs::MetadataExt;

                const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;

                entry.metadata()
                    .ok()
                    .map(|metadata| metadata.file_attributes())
                    .filter(|attr| attr & FILE_ATTRIBUTE_HIDDEN != 0)
                    .is_none()
            }
        } else {
            true
        }
    }
}

impl List {
    fn cd(&mut self,
        collator: &Collator,
        path: &Path,
        lookup: Option<&OsStr>,
        filter: &Filter,
        is_current: bool,
        space: usize,
    ) {
        self.clear();

        let mut readdir = match path.read_dir() {
            Ok(readdir) => readdir,
            Err(err) => {
                self.error = Some((path.into(), err.to_string()));
                self.update_window(space);
                return;
            }
        };

        for entry in readdir.by_ref()
            .take(if is_current { usize::MAX } else { MAX_ENTRY_CAP })
        {
            match entry {
                Ok(entry) => if filter.matches(&entry) {
                    self.queue.push(Entry::new(entry));
                },
                Err(err) => if self.error.is_none() {
                    self.error = Some((path.into(), err.to_string()));
                },
            }
        }

        self.sort(collator);
        self.readdir = Some(readdir);

        self.cur = lookup
            .and_then(|name| self.queue.iter()
                .position(|e| e.name() == name)
            )
            .unwrap_or_default();

        self.update_window(space);
    }

    fn fill(&mut self, path: &Path, collator: &Collator, filter: &Filter) {
        let Some(readdir) = self.readdir.take() else { return };

        for entry in readdir {
            match entry {
                Ok(entry) =>
                    if filter.matches(&entry) {
                        self.queue.push(Entry::new(entry));
                    },

                Err(err) =>
                    if self.error.is_none() {
                        self.error = Some((path.into(), err.to_string()));
                    },
            }
        }

        self.sort(collator);
    }

    fn sort(&mut self, collator: &Collator) {
        self.queue.sort_by(|x, y| match Ord::cmp(&x.ty, &y.ty) {
            Ordering::Equal => file_name_cmp(collator, &x.name(), &y.name()),
            ord => ord
        });
    }

    fn update_window(&mut self, space: usize) {
        if !self.window.contains(&self.cur) || self.window.len() != space {
            self.window = if let Some(start) = self.cur.checked_sub(space) {
                (start + 1)..(self.cur + 1)
            } else {
                0..space
            };
        }
    }

    fn clear(&mut self) {
        self.cur = 0;
        self.queue.clear();
        self.readdir.take();
        self.error = None;
    }

    pub fn error(&self) -> Option<(&Path, &str)> {
        let (path, error) = self.error.as_ref()?;
        Some((path.as_path(), error))
    }

    pub fn len(&self) -> usize {
        self.queue.len()
    }

    #[allow(dead_code)]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn has_more_below(&self) -> bool {
        self.cur + 1 < self.queue.len()
            && self.queue.len() >= self.window.len()
    }

    pub fn get(&self) -> Option<&Entry> {
        self.queue.get(self.cur)
    }

    pub fn take(&self, space: usize) -> impl Iterator<Item = (bool, &Entry)> {
        // a wrapped path line leaves the list fewer rows than its window,
        // scroll the window so the selection stays within the rows drawn
        let start = cmp::max(self.window.start,
            self.cur.saturating_sub(space.saturating_sub(1)));

        self.queue.iter()
            .enumerate()
            .skip(start)
            .map(move |(i, entry)| (i == self.cur, entry))
            .take(self.window.len())
            .take(space)
    }

    fn search_up(&mut self, needle: &str, case_sensitive: bool) -> bool {
        let prev_cur = self.cur;

        if let Some((cur, _)) = self.queue.iter()
            .enumerate()
            .take(self.cur)
            .rev()
            .find(|(_, e)| is_contains(e.name().as_encoded_bytes(), needle, case_sensitive))
        {
            self.cur = cur;
            self.update_window(self.window.len());
        }

        prev_cur != self.cur
    }

    fn search_down(&mut self, needle: &str, case_sensitive: bool) -> bool {
        let prev_cur = self.cur;

        if let Some((cur, _)) = self.queue.iter()
            .enumerate()
            .skip(self.cur + 1)
            .find(|(_, e)| is_contains(e.name().as_encoded_bytes(), needle, case_sensitive))
        {
            self.cur = cur;

            let space = self.window.len();
            self.update_window(space);
        }

        prev_cur != self.cur
    }

    fn move_top(&mut self) -> bool {
        let changed = self.cur != 0;
        self.cur = 0;
        self.update_window(self.window.len());
        changed
    }

    fn move_bottom(&mut self) -> bool {
        let new_cur = self.queue.len().saturating_sub(1);
        let changed = self.cur != new_cur;
        self.cur = new_cur;
        self.update_window(self.window.len());
        changed
    }
}

impl Entry {
    pub fn new(entry: DirEntry) -> Entry {
        let file_type = entry.file_type().ok();

        let ty = if file_type.is_some_and(|ty| ty.is_symlink()) {
            fs::metadata(entry.path())
                .map(|metadata| metadata.file_type())
                .ok()
        } else {
            file_type
        };

        let ty = match ty {
            Some(ty) if ty.is_dir() => EntryType::Dir,
            Some(ty) if ty.is_file() => EntryType::File,
            _ => EntryType::Other
        };

        Entry { entry, ty }
    }

    pub fn path(&self) -> PathBuf {
        self.entry.path()
    }

    pub fn type_(&self) -> EntryType {
        self.ty
    }

    pub fn is_symlink(&self) -> bool {
        self.entry.file_type()
            .ok()
            .is_some_and(|ty| ty.is_symlink())
    }

    pub fn name(&self) -> Cow<'_, OsStr> {
        // TODO use https://github.com/rust-lang/rust/issues/85573

        Cow::Owned(self.entry.file_name())
    }
}

#[test]
fn test_path_selector() -> anyhow::Result<()> {
    use std::fs;
    use std::hash::{ RandomState, BuildHasher };
    use crate::util::ScopeGuard;

    let dir = {
        let tmpfs = std::env::temp_dir();
        let rand = RandomState::new().hash_one(0x42);
        tmpfs.join(rand.to_string())
    };
    let dir = ScopeGuard(dir, |dir| {
        let _ = fs::remove_dir_all(dir);
    });
    let dir = dir.as_ref().as_path();

    fs::create_dir_all(dir.join("home").join("user").join(".config"))?;
    fs::create_dir_all(dir.join("usr").join("bin"))?;
    fs::write(dir.join("home").join("user").join("sek"), "石")?;

    let mut selector = PathSelector::new()?;
    selector.set_space(128, false);

    selector.cd(dir)?;
    assert_eq!(selector.path, dir);
    assert_eq!(selector.current.queue.len(), 2);
    assert_eq!(selector.children.queue.len(), 1);

    selector.down();
    assert_eq!(selector.current.cur, 1);
    selector.right();
    assert_eq!(selector.current.cur, 0);
    assert_eq!(selector.path, dir.join("usr"));
    assert_eq!(selector.parent.queue.len(), 2);
    assert_eq!(selector.current.queue.len(), 1);
    assert_eq!(selector.children.queue.len(), 0);

    selector.down();
    assert_eq!(selector.current.cur, 0);
    selector.up();
    assert_eq!(selector.current.cur, 0);
    selector.right();
    assert_eq!(selector.path, dir.join("usr").join("bin"));
    assert_eq!(selector.parent.queue.len(), 1);
    assert_eq!(selector.current.queue.len(), 0);
    assert_eq!(selector.children.queue.len(), 0);

    selector.cd(&dir.join("home").join("user").join(".config"))?;
    assert_eq!(selector.path, dir.join("home").join("user").join(".config"));
    assert_eq!(selector.parent.queue.len(), 1);
    assert_eq!(selector.current.queue.len(), 0);
    assert_eq!(selector.children.queue.len(), 0);

    selector.left();
    assert_eq!(selector.path, dir.join("home").join("user"));
    assert_eq!(selector.parent.queue.len(), 1);
    assert_eq!(selector.current.queue.len(), 1);
    assert_eq!(selector.children.queue.len(), 0);

    selector.down();
    assert_eq!(selector.parent.queue.len(), 1);
    assert_eq!(selector.current.queue.len(), 1);
    assert_eq!(selector.children.queue.len(), 0);

    selector.right();
    assert_eq!(selector.path, dir.join("home").join("user"));

    selector.left();
    assert_eq!(selector.path, dir.join("home"));
    assert_eq!(selector.parent.queue.len(), 2);
    assert_eq!(selector.current.queue.len(), 1);
    assert_eq!(selector.children.queue.len(), 1);

    #[cfg(unix)] {
        use std::os::unix::fs::PermissionsExt;

        let locked = dir.join("usr").join("locked");
        fs::create_dir_all(&locked)?;
        let locked = ScopeGuard(locked, |locked| {
            let _ = fs::set_permissions(locked, fs::Permissions::from_mode(0o755));
        });

        fs::set_permissions(locked.as_ref(), fs::Permissions::from_mode(0o000))?;

        if fs::read_dir(locked.as_ref()).is_ok() {
            return Ok(());
        }

        selector.clear();
        selector.cd(&dir.join("usr"))?;
        assert_eq!(selector.current.queue.len(), 2);

        selector.current.cur = selector.current.queue.iter()
            .position(|entry| entry.name() == OsStr::new("locked"))
            .unwrap();
        selector.update_children();

        assert_eq!(selector.failed(), Some(locked.as_ref().as_path()));
        assert_eq!(selector.children.queue.len(), 0);
        assert!(selector.children.error().is_some());

        selector.right();
        assert_eq!(selector.path, *locked.as_ref());
        assert_eq!(selector.current.queue.len(), 0);
        assert!(selector.current.error().is_some());
        assert_eq!(selector.parent.queue.len(), 2);
        assert_eq!(selector.failed(), Some(locked.as_ref().as_path()));

        selector.left();
        assert_eq!(selector.path, dir.join("usr"));
        assert_eq!(selector.current.queue.len(), 2);
        assert_eq!(selector.failed(), Some(locked.as_ref().as_path()));
        assert!(selector.children.error().is_some());
    }

    Ok(())
}
