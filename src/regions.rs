//! Region inference and the escape check (Xir's own pass, before LLVM).
//!
//! Regions are static scopes: a function frame, one loop iteration, or the
//! caller-provided return region. Every allocation site gets the region of the
//! longest-lived place its value can flow into. Two rules make this sound
//! without a GC or ownership syntax:
//! - E0601: a value allocated inside a loop iteration may not flow to a place
//!   that outlives the iteration (a variable declared outside the loop, the
//!   return value, a spawned task). Memory never grows per iteration in hiding.
//! - Task handles never leave their scope (types enforce it, E0602), and every
//!   scope joins its tasks before its region is freed.

use crate::ast::*;
use crate::check::{Iface, Sigs};
use crate::diag::{Diags, Span};
use std::collections::{HashMap, HashSet};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Place {
    Frame,
    Loop(LoopId),
    /// The caller-provided region for the return value.
    Ret,
}

#[derive(Clone, Debug, Default)]
pub struct FnRegions {
    pub alloc: HashMap<SiteId, Place>,
    pub frame: bool,
    pub loops: HashSet<LoopId>,
}

pub type Regions = HashMap<String, FnRegions>;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Node {
    Alloc(SiteId),
    Var(VarId),
    Ret,
    Frame,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Home {
    Param,
    Frame,
    Loop(LoopId),
}

#[derive(Default)]
struct Graph {
    edges: Vec<(Node, Node)>,
    homes: HashMap<VarId, (Home, String, Span)>,
    sites: HashMap<SiteId, (Home, Span)>,
    loop_parent: HashMap<LoopId, Option<LoopId>>,
    loops: Vec<LoopId>,
}

/// Fill `ret_alias` in `sigs`, then compute placements and report escapes.
pub fn infer(
    m: &Module,
    sigs: &mut Sigs,
    ifaces: &HashMap<String, Iface>,
    diags: &mut Diags,
) -> Regions {
    // summaries grow monotonically; iterate to a fixed point
    loop {
        let mut changed = false;
        for f in &m.funcs {
            let Some(body) = &f.body else { continue };
            let g = build(f, body, sigs, ifaces);
            let mut alias: Vec<usize> = f
                .params
                .iter()
                .enumerate()
                .filter(|(_, p)| {
                    p.ty.carries_region() && reaches(&g, Node::Var(p.id)).contains(&Node::Ret)
                })
                .map(|(i, _)| i)
                .collect();
            alias.sort();
            let s = sigs.get_mut(&f.name).unwrap();
            if s.ret_alias != alias {
                s.ret_alias = alias;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    let mut out = Regions::new();
    for f in &m.funcs {
        let Some(body) = &f.body else { continue };
        let g = build(f, body, sigs, ifaces);
        let mut fr = FnRegions::default();
        let mut sites: Vec<(&SiteId, &(Home, Span))> = g.sites.iter().collect();
        sites.sort_by_key(|(_, (_, s))| (s.line, s.col));
        for (site, (pos, span)) in sites {
            let sinks = reaches(&g, Node::Alloc(*site));
            let mut place = match pos {
                Home::Loop(l) => Place::Loop(*l),
                _ => Place::Frame,
            };
            if let Home::Loop(l) = pos {
                if let Some(what) = escaping_sink(&g, &sinks, *l) {
                    diags.err(
                        *span,
                        "E0601",
                        format!("value allocated in this loop escapes the iteration via {what}; allocate it before the loop and fill it with copy(dst, src)"),
                    );
                    continue;
                }
            } else if sinks.contains(&Node::Ret) {
                place = Place::Ret;
            }
            match place {
                Place::Frame => fr.frame = true,
                Place::Loop(l) => {
                    fr.loops.insert(l);
                }
                Place::Ret => {}
            }
            fr.alloc.insert(*site, place);
        }
        out.insert(f.name.clone(), fr);
    }
    out
}

fn reaches(g: &Graph, from: Node) -> HashSet<Node> {
    let mut seen = HashSet::new();
    let mut stack = vec![from];
    while let Some(n) = stack.pop() {
        for (a, b) in &g.edges {
            if *a == n && seen.insert(*b) {
                stack.push(*b);
            }
        }
    }
    seen
}

fn inside(g: &Graph, inner: LoopId, outer: LoopId) -> bool {
    let mut cur = Some(inner);
    while let Some(l) = cur {
        if l == outer {
            return true;
        }
        cur = g.loop_parent.get(&l).copied().flatten();
    }
    false
}

/// A sink that outlives loop `l`, described for the diagnostic.
fn escaping_sink(g: &Graph, sinks: &HashSet<Node>, l: LoopId) -> Option<String> {
    let mut list: Vec<&Node> = sinks.iter().collect();
    list.sort_by_key(|n| match n {
        Node::Var(v) => (0, *v),
        Node::Ret => (1, 0),
        Node::Frame => (2, 0),
        Node::Alloc(s) => (3, *s),
    });
    for n in list {
        match n {
            Node::Ret => return Some("the return value".into()),
            Node::Frame => return Some("a spawned task".into()),
            Node::Var(v) => {
                let (home, name, span) = &g.homes[v];
                let outside = match home {
                    Home::Param | Home::Frame => true,
                    Home::Loop(h) => !inside(g, *h, l),
                };
                if outside {
                    return Some(format!("`{name}` (declared at {}:{})", span.line, span.col));
                }
            }
            Node::Alloc(_) => {}
        }
    }
    None
}

struct Builder<'a> {
    g: Graph,
    sigs: &'a Sigs,
    ifaces: &'a HashMap<String, Iface>,
}

fn build(f: &Func, body: &Block, sigs: &Sigs, ifaces: &HashMap<String, Iface>) -> Graph {
    let mut b = Builder {
        g: Graph::default(),
        sigs,
        ifaces,
    };
    for p in &f.params {
        b.g.homes
            .insert(p.id, (Home::Param, p.name.clone(), p.span));
    }
    b.block(body);
    b.g
}

impl Builder<'_> {
    fn here(&self) -> Home {
        match self.g.loops.last() {
            Some(l) => Home::Loop(*l),
            None => Home::Frame,
        }
    }

    fn flow(&mut self, srcs: Vec<Node>, sink: Node) {
        for s in srcs {
            self.g.edges.push((s, sink));
        }
    }

    fn block(&mut self, b: &Block) {
        for s in &b.stmts {
            self.stmt(s);
        }
    }

    fn stmt(&mut self, s: &Stmt) {
        match &s.kind {
            StmtKind::Let { name, id, init, .. } => {
                let src = self.expr(init);
                let home = self.here();
                self.g.homes.insert(*id, (home, name.clone(), s.span));
                self.flow(src, Node::Var(*id));
            }
            StmtKind::Assign { target, value } => {
                let src = self.expr(value);
                self.expr(target);
                if let ExprKind::Var(_, id) = &target.kind {
                    self.flow(src, Node::Var(*id));
                }
            }
            StmtKind::If { cond, then, els } => {
                self.expr(cond);
                self.block(then);
                if let Some(e) = els {
                    self.block(e);
                }
            }
            StmtKind::While { id, cond, body } => {
                self.expr(cond);
                let parent = self.g.loops.last().copied();
                self.g.loop_parent.insert(*id, parent);
                self.g.loops.push(*id);
                self.block(body);
                self.g.loops.pop();
            }
            StmtKind::Ret(Some(e)) => {
                let src = self.expr(e);
                self.flow(src, Node::Ret);
            }
            StmtKind::Expr(e) => {
                self.expr(e);
            }
            StmtKind::Block(b) => self.block(b),
            StmtKind::Ret(None) | StmtKind::Break | StmtKind::Continue => {}
        }
    }

    fn alloc(&mut self, e: &Expr) -> Node {
        let home = self.here();
        self.g.sites.insert(e.site, (home, e.span));
        Node::Alloc(e.site)
    }

    /// Visit `e`; return the region-carrying values it may evaluate to.
    fn expr(&mut self, e: &Expr) -> Vec<Node> {
        match &e.kind {
            ExprKind::Var(_, id) => {
                if e.ty.carries_region() {
                    vec![Node::Var(*id)]
                } else {
                    vec![]
                }
            }
            ExprKind::Unary(_, a) | ExprKind::Cast(a, _) | ExprKind::ArrayRepeat(a, _) => {
                self.expr(a);
                vec![]
            }
            ExprKind::Binary(_, a, b) | ExprKind::Index(a, b) => {
                self.expr(a);
                self.expr(b);
                vec![]
            }
            ExprKind::ArrayLit(es) => {
                for x in es {
                    self.expr(x);
                }
                vec![]
            }
            ExprKind::Try(inner) => self.expr(inner),
            ExprKind::Spawn(call) => {
                let ExprKind::Call(callee, args) = &call.kind else {
                    unreachable!()
                };
                // arguments and the result region must live until the scope joins the task
                for a in args {
                    let src = self.expr(a);
                    self.flow(src, Node::Frame);
                }
                if self.ret_of(callee).is_some_and(|t| t.carries_region()) {
                    let n = self.alloc(e);
                    self.flow(vec![n], Node::Frame);
                    vec![n]
                } else {
                    vec![]
                }
            }
            ExprKind::Call(callee, args) => {
                let arg_srcs: Vec<Vec<Node>> = args.iter().map(|a| self.expr(a)).collect();
                match callee {
                    Callee::Named(n) if self.sigs.get(n).is_none() => match n.as_str() {
                        "buf" | "read_file" => vec![self.alloc(e)],
                        "val" | "ok" | "wait" => arg_srcs.into_iter().next().unwrap_or_default(),
                        _ => vec![],
                    },
                    _ => {
                        let Some(sig) = self.sig_of(callee) else {
                            return vec![];
                        };
                        let mut out = Vec::new();
                        if sig.ret.carries_region() {
                            out.push(self.alloc(e));
                            for i in &sig.ret_alias {
                                out.extend(arg_srcs.get(*i).cloned().unwrap_or_default());
                            }
                        }
                        out
                    }
                }
            }
            ExprKind::Int(..) | ExprKind::Float(..) | ExprKind::Bool(_) | ExprKind::Str(_) => {
                vec![]
            }
        }
    }

    fn sig_of(&self, c: &Callee) -> Option<crate::check::FnSig> {
        match c {
            Callee::Named(n) => self.sigs.get(n).cloned(),
            Callee::Module(m, f) => self.ifaces.get(m).and_then(|i| i.funcs.get(f)).cloned(),
        }
    }

    fn ret_of(&self, c: &Callee) -> Option<Ty> {
        self.sig_of(c).map(|s| s.ret)
    }
}
