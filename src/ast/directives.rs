//! Blade blocks own their branches. Each branch contains nested blocks and
//! opaque source chunks that are handed off to the surrounding language.

use std::slice;

use super::grammar::{BlockKind, Directive, block_spec, is_alternate, is_terminal_alternate};

#[derive(Clone, Copy)]
struct BlockId(usize);

#[derive(Clone, Copy)]
pub(crate) struct Header<'a> {
    pub(crate) source: &'a str,
    pub(crate) boundary: usize,
}

enum Child<T> {
    Block(BlockId),
    Content(T),
}

struct Branch<'a, T> {
    header: Header<'a>,
    body: Vec<Child<T>>,
}

pub(crate) struct Block<'a, T = ()> {
    pub(crate) name: String,
    pub(crate) ends: Vec<String>,
    pub(crate) saw_else: bool,
    parent: Option<BlockId>,
    branches: Vec<Branch<'a, T>>,
    closing: Option<Header<'a>>,
}

impl<'a, T> Block<'a, T> {
    pub(crate) fn opening(&self) -> Header<'a> {
        self.branches[0].header
    }

    pub(crate) fn single_branch(&self) -> Option<(Header<'a>, Header<'a>)> {
        (self.branches.len() == 1).then_some((self.opening(), self.closing?))
    }

    fn related(&self) -> Related {
        Related {
            opening: self.opening().boundary,
            previous: self.branches.last().unwrap().header.boundary,
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Related {
    pub(crate) opening: usize,
    pub(crate) previous: usize,
}

pub(crate) enum Transition {
    Close(Related),
    Alternate(Related),
}

pub(crate) struct Directives<'a, T = ()> {
    root: Vec<Child<T>>,
    blocks: Vec<Block<'a, T>>,
    active: Option<BlockId>,
}

impl<T> Default for Directives<'_, T> {
    fn default() -> Self {
        Self {
            root: Vec::new(),
            blocks: Vec::new(),
            active: None,
        }
    }
}

impl<'a, T> Directives<'a, T> {
    pub(crate) fn current(&self) -> Option<&Block<'a, T>> {
        self.active.map(|id| &self.blocks[id.0])
    }

    pub(crate) fn current_mut(&mut self) -> Option<&mut Block<'a, T>> {
        self.active.map(|id| &mut self.blocks[id.0])
    }

    fn children_mut(&mut self) -> &mut Vec<Child<T>> {
        match self.active {
            Some(id) => &mut self.blocks[id.0].branches.last_mut().unwrap().body,
            None => &mut self.root,
        }
    }

    pub(crate) fn content(&mut self, content: T) {
        self.children_mut().push(Child::Content(content));
    }

    pub(crate) fn open(&mut self, name: String, ends: Vec<String>, opening: Header<'a>) {
        let id = BlockId(self.blocks.len());
        self.children_mut().push(Child::Block(id));
        self.blocks.push(Block {
            name,
            ends,
            saw_else: false,
            parent: self.active,
            branches: vec![Branch {
                header: opening,
                body: Vec::new(),
            }],
            closing: None,
        });
        self.active = Some(id);
    }

    pub(crate) fn alternate(&mut self, header: Header<'a>, terminal: bool) -> Option<Related> {
        let block = self.current_mut()?;
        let related = block.related();
        block.branches.push(Branch {
            header,
            body: Vec::new(),
        });
        block.saw_else = terminal;
        Some(related)
    }

    pub(crate) fn close(&mut self, header: Header<'a>) -> Option<Related> {
        let block = self.current_mut()?;
        let related = block.related();
        block.closing = Some(header);
        self.active = block.parent;
        Some(related)
    }

    pub(crate) fn transition(
        &mut self,
        directive: &Directive<'a>,
        boundary: usize,
    ) -> Option<Transition> {
        let block = self.current()?;
        let name = &directive.keyword;
        let arguments = directive.arguments;
        let header = Header {
            source: directive.source,
            boundary,
        };
        if arguments.is_empty() && block.ends.contains(name) {
            self.close(header).map(Transition::Close)
        } else if !block.saw_else && is_alternate(&block.name, name, arguments) {
            self.alternate(header, is_terminal_alternate(name, arguments))
                .map(Transition::Alternate)
        } else {
            None
        }
    }

    pub(crate) fn first_unclosed(&self) -> Option<&Block<'a, T>> {
        self.active?;
        self.blocks.iter().find(|block| block.closing.is_none())
    }

    pub(crate) fn top_level_bounds(&self) -> impl Iterator<Item = (Header<'a>, Header<'a>)> {
        self.blocks
            .iter()
            .filter(|block| block.parent.is_none())
            .filter_map(|block| Some((block.opening(), block.closing?)))
    }

    pub(crate) fn sibling_pairs(&self) -> impl Iterator<Item = (&Block<'a, T>, &Block<'a, T>)> {
        let branches = self.blocks.iter().flat_map(|block| &block.branches);
        std::iter::once(&self.root)
            .chain(branches.map(|branch| &branch.body))
            .flat_map(move |body| {
                let mut previous = None;
                body.iter().filter_map(move |child| {
                    let Child::Block(id) = child else { return None };
                    let block = &self.blocks[id.0];
                    Some((previous.replace(block)?, block))
                })
            })
    }

    pub(crate) fn loop_conditional_contents(
        &self,
    ) -> impl Iterator<Item = impl Iterator<Item = &T>> {
        self.blocks.iter().filter_map(|block| {
            if block.branches.len() != 1 || block_spec(&block.name)?.kind != BlockKind::Conditional
            {
                return None;
            }
            let ancestors = std::iter::successors(block.parent, |id| self.blocks[id.0].parent);
            if !ancestors.into_iter().any(|id| {
                block_spec(&self.blocks[id.0].name).is_some_and(|spec| spec.kind.is_loop())
            }) {
                return None;
            }
            let body = &block.branches[0].body;
            body.iter()
                .all(|child| matches!(child, Child::Content(_)))
                .then(|| {
                    body.iter().filter_map(|child| match child {
                        Child::Content(content) => Some(content),
                        Child::Block(_) => None,
                    })
                })
        })
    }

    pub(crate) fn events(&self) -> Events<'_, 'a, T> {
        Events {
            blocks: &self.blocks,
            stack: vec![Frame::Body(self.root.iter())],
        }
    }
}

pub(crate) enum Event<'tree, T> {
    Boundary(usize),
    Content(&'tree T),
}

enum Frame<'tree, 'a, T> {
    Body(slice::Iter<'tree, Child<T>>),
    Branches(slice::Iter<'tree, Branch<'a, T>>),
    Close(usize),
}

pub(crate) struct Events<'tree, 'a, T> {
    blocks: &'tree [Block<'a, T>],
    stack: Vec<Frame<'tree, 'a, T>>,
}

impl<'tree, T> Iterator for Events<'tree, '_, T> {
    type Item = Event<'tree, T>;

    fn next(&mut self) -> Option<Self::Item> {
        loop {
            match self.stack.last_mut()? {
                Frame::Body(body) => match body.next() {
                    Some(Child::Content(content)) => return Some(Event::Content(content)),
                    Some(Child::Block(id)) => {
                        let block = &self.blocks[id.0];
                        if let Some(closing) = block.closing {
                            self.stack.push(Frame::Close(closing.boundary));
                        }
                        self.stack.push(Frame::Branches(block.branches.iter()));
                        continue;
                    }
                    None => {}
                },
                Frame::Branches(branches) => {
                    if let Some(branch) = branches.next() {
                        self.stack.push(Frame::Body(branch.body.iter()));
                        return Some(Event::Boundary(branch.header.boundary));
                    }
                }
                Frame::Close(boundary) => {
                    let boundary = *boundary;
                    self.stack.pop();
                    return Some(Event::Boundary(boundary));
                }
            }
            self.stack.pop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relates_nested_branches_to_their_own_opening_and_previous_arm() {
        let mut tree = Directives::<()>::default();
        let header = |source, boundary| Header { source, boundary };
        tree.open("if".into(), vec!["endif".into()], header("@if ($a)", 0));
        tree.open("if".into(), vec!["endif".into()], header("@if ($b)", 1));
        let inner = tree.alternate(header("@else", 2), true).unwrap();
        assert_eq!((inner.opening, inner.previous), (1, 1));
        let inner = tree.close(header("@endif", 3)).unwrap();
        assert_eq!((inner.opening, inner.previous), (1, 2));
        assert_eq!(tree.current().unwrap().opening().source, "@if ($a)");
        let outer = tree.alternate(header("@else", 4), true).unwrap();
        assert_eq!((outer.opening, outer.previous), (0, 0));
        let outer = tree.close(header("@endif", 5)).unwrap();
        assert_eq!((outer.opening, outer.previous), (0, 4));
        assert!(tree.first_unclosed().is_none());
    }

    #[test]
    fn walks_content_in_its_own_arm_and_returns_to_the_parent_body() {
        let mut tree = Directives::default();
        let header = |boundary| Header {
            source: "",
            boundary,
        };
        tree.content("outside");
        tree.open("if".into(), vec!["endif".into()], header(0));
        tree.content("first arm");
        tree.alternate(header(1), true).unwrap();
        tree.open("foreach".into(), vec!["endforeach".into()], header(2));
        tree.content("loop body");
        tree.close(header(3)).unwrap();
        tree.content("second arm");
        tree.close(header(4)).unwrap();
        tree.content("after");

        let outer = &tree.blocks[0];
        assert!(matches!(
            outer.branches[0].body[..],
            [Child::Content("first arm")]
        ));
        assert!(matches!(
            outer.branches[1].body[..],
            [Child::Block(BlockId(1)), Child::Content("second arm")]
        ));
        let events: Vec<_> = tree
            .events()
            .map(|event| match event {
                Event::Boundary(index) => index.to_string(),
                Event::Content(source) => source.to_string(),
            })
            .collect();
        assert_eq!(
            events,
            [
                "outside",
                "0",
                "first arm",
                "1",
                "2",
                "loop body",
                "3",
                "second arm",
                "4",
                "after"
            ]
        );
    }
}
