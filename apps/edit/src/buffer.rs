//! The text: lines of chars, with operation-based undo (each step records what was
//! inserted or deleted where, not a copy of the buffer, so big files stay cheap).

/// A place in the text: line and char index in it (col may equal the line's length).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub struct Pos { pub line: usize, pub col: usize }

impl Pos {
    pub const fn new(line: usize, col: usize) -> Pos { Pos { line, col } }
}

#[derive(Debug, Clone)]
enum Op {
    Insert { at: Pos, text: String },
    Delete { at: Pos, text: String },
}

#[derive(Debug, Clone)]
struct Step {
    ops: Vec<Op>,
    /// Where the cursor was before the step (undo puts it back there).
    before: Pos,
    /// Where it was after (redo puts it there).
    after: Pos,
    id: u64,
}

pub struct Buffer {
    pub lines: Vec<Vec<char>>,
    undo: Vec<Step>,
    redo: Vec<Step>,
    next_id: u64,
    /// The undo step the file on disk matches (0: none, the text as loaded).
    saved: u64,
    /// The last step may take more typed chars (cleared by moves, saves, other edits).
    merge: bool,
    /// The file had "\r\n" line ends (kept on save).
    pub crlf: bool,
}

impl Default for Buffer {
    fn default() -> Buffer { Buffer::new("") }
}

impl Buffer {
    pub fn new(text: &str) -> Buffer {
        let crlf = text.contains("\r\n");
        let lines = text.split('\n').map(|l| l.strip_suffix('\r').unwrap_or(l).chars().collect()).collect();
        Buffer { lines, undo: Vec::new(), redo: Vec::new(), next_id: 1, saved: 0, merge: false, crlf }
    }

    /// The whole text, as it would be saved.
    pub fn text(&self) -> String {
        let nl = if self.crlf { "\r\n" } else { "\n" };
        let mut s = String::new();
        for (i, l) in self.lines.iter().enumerate() {
            if i > 0 { s.push_str(nl); }
            s.extend(l.iter());
        }
        s
    }

    pub fn line_len(&self, line: usize) -> usize { self.lines[line].len() }
    pub fn end(&self) -> Pos { let l = self.lines.len() - 1; Pos::new(l, self.lines[l].len()) }
    pub fn clamp(&self, p: Pos) -> Pos {
        let line = p.line.min(self.lines.len() - 1);
        Pos::new(line, p.col.min(self.lines[line].len()))
    }

    fn top_id(&self) -> u64 { self.undo.last().map_or(0, |s| s.id) }
    pub fn modified(&self) -> bool { self.top_id() != self.saved }
    pub fn mark_saved(&mut self) { self.saved = self.top_id(); self.merge = false; }
    /// End the current typing run: the next edit is its own undo step.
    pub fn break_merge(&mut self) { self.merge = false; }

    /// The text between `a` and `b` (in either order).
    pub fn slice(&self, a: Pos, b: Pos) -> String {
        let (a, b) = (a.min(b), a.max(b));
        if a.line == b.line { return self.lines[a.line][a.col..b.col].iter().collect(); }
        let mut s: String = self.lines[a.line][a.col..].iter().collect();
        for l in a.line + 1..b.line {
            s.push('\n');
            s.extend(self.lines[l].iter());
        }
        s.push('\n');
        s.extend(self.lines[b.line][..b.col].iter());
        s
    }

    fn raw_insert(&mut self, at: Pos, text: &str) -> Pos {
        let tail = self.lines[at.line].split_off(at.col);
        let mut line = at.line;
        let mut parts = text.split('\n');
        self.lines[line].extend(parts.next().unwrap_or("").chars().filter(|&c| c != '\r'));
        for p in parts {
            line += 1;
            self.lines.insert(line, p.chars().filter(|&c| c != '\r').collect());
        }
        let end = Pos::new(line, self.lines[line].len());
        self.lines[line].extend(tail);
        end
    }

    fn raw_delete(&mut self, a: Pos, b: Pos) -> String {
        let s = self.slice(a, b);
        let tail: Vec<char> = self.lines[b.line][b.col..].to_vec();
        self.lines[a.line].truncate(a.col);
        self.lines[a.line].extend(tail);
        self.lines.drain(a.line + 1..=b.line);
        s
    }

    /// `mergeable`: may join the typing run before it; `more`: may be joined by the next.
    fn push(&mut self, op: Op, before: Pos, after: Pos, mergeable: bool, more: bool) {
        self.redo.clear();
        if mergeable && self.merge {
            if let Some(Step { ops, after: a, .. }) = self.undo.last_mut() {
                if let (Some(Op::Insert { at, text }), Op::Insert { text: t, .. }) = (ops.last_mut(), &op) {
                    // Only if this typing continues where the last left off.
                    if *a == before && end_of(*at, text) == before {
                        text.push_str(t);
                        *a = after;
                        self.merge = more;
                        return;
                    }
                }
            }
        }
        let id = self.next_id;
        self.next_id += 1;
        self.undo.push(Step { ops: vec![op], before, after, id });
        self.merge = more;
    }

    /// Insert `text` at `at` (as its own undo step, or added to a typing run when
    /// `typing`); returns where it ends.
    pub fn insert(&mut self, at: Pos, text: &str, typing: bool) -> Pos {
        let text = text.replace("\r\n", "\n").replace('\r', "\n");
        if text.is_empty() { return at; }
        let end = self.raw_insert(at, &text);
        let typing = typing && !text.contains('\n');
        let more = typing && !text.ends_with(' ');
        self.push(Op::Insert { at, text }, at, end, typing, more);
        end
    }

    /// Delete between `a` and `b` (either order); returns where the cursor goes.
    pub fn delete(&mut self, a: Pos, b: Pos) -> Pos {
        let (a, b) = (a.min(b), a.max(b));
        if a == b { return a; }
        let text = self.raw_delete(a, b);
        self.push(Op::Delete { at: a, text }, b, a, false, false);
        a
    }

    /// Replace `a..b` with `text` as one undo step; returns where it ends.
    pub fn replace(&mut self, a: Pos, b: Pos, text: &str) -> Pos {
        let (a, b) = (a.min(b), a.max(b));
        if a == b { return self.insert(a, text, false); }
        let text = text.replace("\r\n", "\n");
        let old = self.raw_delete(a, b);
        let end = self.raw_insert(a, &text);
        self.redo.clear();
        let id = self.next_id;
        self.next_id += 1;
        self.undo.push(Step { ops: vec![Op::Delete { at: a, text: old }, Op::Insert { at: a, text }], before: b, after: end, id });
        self.merge = false;
        end
    }

    /// Several edits (applied in order, positions as of each) as one undo step.
    pub fn group(&mut self, before: Pos, f: impl FnOnce(&mut Buffer)) {
        let n = self.undo.len();
        f(self);
        if self.undo.len() > n + 1 {
            let id = self.undo[n].id;
            let after = self.undo.last().unwrap().after;
            let ops = self.undo.drain(n..).flat_map(|s| s.ops).collect();
            self.undo.push(Step { ops, before, after, id });
        }
        self.merge = false;
    }

    fn apply(&mut self, op: &Op, reverse: bool) {
        match (op, reverse) {
            (Op::Insert { at, text }, false) | (Op::Delete { at, text }, true) => { self.raw_insert(*at, text); }
            (Op::Insert { at, text }, true) | (Op::Delete { at, text }, false) => { let e = end_of(*at, text); self.raw_delete(*at, e); }
        }
    }

    /// Undo a step; returns where the cursor goes.
    pub fn undo(&mut self) -> Option<Pos> {
        let s = self.undo.pop()?;
        for op in s.ops.iter().rev() { self.apply(op, true); }
        let p = s.before;
        self.redo.push(s);
        self.merge = false;
        Some(self.clamp(p))
    }

    pub fn redo(&mut self) -> Option<Pos> {
        let s = self.redo.pop()?;
        for op in &s.ops { self.apply(op, false); }
        let p = s.after;
        self.undo.push(s);
        self.merge = false;
        Some(self.clamp(p))
    }

    /// The next match of `needle` at or after `from` (wrapping around). Case is
    /// ignored unless the needle has capitals. Returns its start and end.
    pub fn find(&self, needle: &str, from: Pos) -> Option<(Pos, Pos)> {
        let fold = !needle.chars().any(char::is_uppercase);
        let norm = |c: char| if fold { c.to_lowercase().next().unwrap_or(c) } else { c };
        let n: Vec<char> = needle.chars().map(norm).collect();
        if n.is_empty() || n.contains(&'\n') { return None; }
        let count = self.lines.len();
        for k in 0..=count {
            let li = (from.line + k) % count;
            let line: Vec<char> = self.lines[li].iter().map(|&c| norm(c)).collect();
            let start = if k == 0 { from.col } else { 0 };
            let stop = if k == count { from.col + n.len() } else { usize::MAX };
            if line.len() < n.len() { continue; }
            for c in start..=line.len() - n.len() {
                if c + n.len() > stop { break; }
                if line[c..c + n.len()] == n[..] { return Some((Pos::new(li, c), Pos::new(li, c + n.len()))); }
            }
        }
        None
    }
}

/// Where `text` ends when it starts at `at`.
fn end_of(at: Pos, text: &str) -> Pos {
    let n = text.matches('\n').count();
    if n == 0 { Pos::new(at.line, at.col + text.chars().count()) }
    else { Pos::new(at.line + n, text.rsplit('\n').next().unwrap().chars().count()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn edit_undo_redo() {
        let mut b = Buffer::new("hello\nworld\n");
        assert_eq!(b.lines.len(), 3);
        assert_eq!(b.text(), "hello\nworld\n");
        let e = b.insert(Pos::new(0, 5), ",\nbig", false);
        assert_eq!(e, Pos::new(1, 3));
        assert_eq!(b.text(), "hello,\nbig\nworld\n");
        assert!(b.modified());
        assert_eq!(b.slice(Pos::new(0, 3), Pos::new(2, 2)), "lo,\nbig\nwo");
        b.delete(Pos::new(0, 3), Pos::new(2, 2));
        assert_eq!(b.text(), "helrld\n");
        assert_eq!(b.undo(), Some(Pos::new(2, 2)));
        assert_eq!(b.text(), "hello,\nbig\nworld\n");
        assert_eq!(b.undo(), Some(Pos::new(0, 5)));
        assert_eq!(b.text(), "hello\nworld\n");
        assert!(!b.modified());
        assert_eq!(b.undo(), None);
        b.redo();
        b.redo();
        assert_eq!(b.text(), "helrld\n");
        b.mark_saved();
        assert!(!b.modified());
        b.undo();
        assert!(b.modified());
    }

    #[test]
    fn typing_merges() {
        let mut b = Buffer::new("");
        let mut p = Pos::default();
        for c in ["a", "b", "c"] { p = b.insert(p, c, true); }
        p = b.insert(p, " ", true);
        for c in ["d", "e"] { p = b.insert(p, c, true); }
        assert_eq!(b.text(), "abc de");
        b.undo();
        assert_eq!(b.text(), "abc ");
        b.undo();
        assert_eq!(b.text(), "");
        // A move in between ends the run.
        let mut b = Buffer::new("xy");
        b.insert(Pos::new(0, 0), "1", true);
        b.break_merge();
        b.insert(Pos::new(0, 1), "2", true);
        b.undo();
        assert_eq!(b.text(), "1xy");
    }

    #[test]
    fn replace_group_crlf() {
        let mut b = Buffer::new("a\r\nb\r\n");
        assert!(b.crlf);
        assert_eq!(b.lines[0], vec!['a']);
        b.replace(Pos::new(0, 0), Pos::new(1, 1), "x\ny\nz");
        assert_eq!(b.text(), "x\r\ny\r\nz\r\n");
        b.undo();
        assert_eq!(b.text(), "a\r\nb\r\n");
        let mut b = Buffer::new("one\ntwo");
        b.group(Pos::default(), |b| {
            b.insert(Pos::new(0, 0), "  ", false);
            b.insert(Pos::new(1, 0), "  ", false);
        });
        assert_eq!(b.text(), "  one\n  two");
        b.undo();
        assert_eq!(b.text(), "one\ntwo");
    }

    #[test]
    fn find_wraps_and_folds() {
        let b = Buffer::new("Foo bar\nbaz foo\nqux");
        assert_eq!(b.find("foo", Pos::new(0, 0)), Some((Pos::new(0, 0), Pos::new(0, 3))));
        assert_eq!(b.find("foo", Pos::new(0, 1)), Some((Pos::new(1, 4), Pos::new(1, 7))));
        assert_eq!(b.find("foo", Pos::new(1, 5)), Some((Pos::new(0, 0), Pos::new(0, 3))));
        assert_eq!(b.find("Foo", Pos::new(0, 1)), Some((Pos::new(0, 0), Pos::new(0, 3))));
        assert_eq!(b.find("nope", Pos::new(0, 0)), None);
    }
}
