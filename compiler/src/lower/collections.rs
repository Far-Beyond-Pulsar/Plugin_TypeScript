//! Arrays and maps: their literals, their methods, `for..of` over them, and
//! the places a change to one is written back to.
//!
//! The VM's lists and maps are values: an operation that changes one makes a
//! new one. A change in a script (`this.items.push(x)`, `grid[y][x] = 1`) is
//! therefore written back to where the collection lives, through [`Place`].
//! A change that JavaScript would show somewhere else too (to a parameter, or
//! to a variable that was copied from another) is an error, so that no script
//! silently behaves differently from the TypeScript it reads as.

use oxc_ast::ast::{
    Argument, ArrayExpression, ArrayExpressionElement, ArrayPatternElement, BindingPattern,
    Expression, ForOfStatement, ForStatementLeft, NewExpression,
};
use oxc_span::{GetSpan, Span};
use pulsar_script_vm::{BinOp, CollOp, Constant, Instr, Reg, Type};

use super::{lookup, numeric_literal, Cx, Fx, Val};
use crate::declarations::ts_type;

/// Where a value lives, so that a new one can be stored there.
pub(super) enum Place {
    Local(Reg, Type),
    Field(u32, Type),
    /// An element of the array at `base`.
    Index(Box<Place>, Reg, Type),
    /// The value of a key of the map at `base`.
    Entry(Box<Place>, Reg, Type),
    /// A value that lives nowhere, such as what a method returned.
    Value(Reg, Type),
}

impl Place {
    pub(super) fn ty(&self) -> &Type {
        match self {
            Self::Local(_, ty)
            | Self::Field(_, ty)
            | Self::Index(_, _, ty)
            | Self::Entry(_, _, ty)
            | Self::Value(_, ty) => ty,
        }
    }

    /// The local variable the place is in, if it is in one.
    fn root_local(&self) -> Option<Reg> {
        match self {
            Self::Local(reg, _) => Some(*reg),
            Self::Index(base, ..) | Self::Entry(base, ..) => base.root_local(),
            Self::Field(..) | Self::Value(..) => None,
        }
    }
}

/// Whether a value of `ty` holds an array or a map that could be changed.
pub(super) fn is_collection(ty: &Type) -> bool {
    match ty {
        Type::List(_) | Type::Map(..) => true,
        Type::Tuple(items) => items.iter().any(is_collection),
        _ => false,
    }
}

/// Array methods that take a function, which script classes do not have.
const CALLBACK_METHODS: &[&str] = &[
    "map",
    "filter",
    "forEach",
    "find",
    "findIndex",
    "some",
    "every",
    "reduce",
    "sort",
    "flatMap",
];

const ARRAY_MEMBERS: &[&str] = &[
    "length", "push", "pop", "shift", "unshift", "splice", "includes", "indexOf",
];

const MAP_MEMBERS: &[&str] = &[
    "size", "get", "set", "has", "delete", "clear", "keys", "values", "entries",
];

impl Cx<'_, '_> {
    // ---- places ----------------------------------------------------------------

    /// `expr` as somewhere a value can be written back to; a value that has no
    /// such place is a [`Place::Value`].
    pub(super) fn place(&mut self, f: &mut Fx, expr: &Expression<'_>) -> Option<Place> {
        match expr {
            Expression::ParenthesizedExpression(p) => self.place(f, &p.expression),
            Expression::TSNonNullExpression(n) => self.place(f, &n.expression),
            Expression::Identifier(id) if lookup(f, id.name.as_str()).is_some() => {
                let local = lookup(f, id.name.as_str())?;
                Some(Place::Local(local.reg, local.ty))
            }
            Expression::StaticMemberExpression(member)
                if matches!(member.object, Expression::ThisExpression(_))
                    && self.modb.variable(member.property.name.as_str()).is_some() =>
            {
                let (var, ty) = self.modb.variable(member.property.name.as_str())?;
                Some(Place::Field(var, ty.clone()))
            }
            Expression::ComputedMemberExpression(member) => {
                let base = self.place(f, &member.object)?;
                self.element_place(f, base, &member.expression, member.span)
            }
            // `map.get(key)` names the value in the map.
            Expression::CallExpression(call) => {
                if let Expression::StaticMemberExpression(member) = &call.callee {
                    if member.property.name == "get" && call.arguments.len() == 1 {
                        if let Some(key) = call.arguments[0].as_expression() {
                            if self.is_map(f, &member.object) {
                                let base = self.place(f, &member.object)?;
                                let Type::Map(key_type, value) = base.ty().clone() else {
                                    return None;
                                };
                                let key = self.typed(f, key, &key_type)?;
                                return Some(Place::Entry(Box::new(base), key, *value));
                            }
                        }
                    }
                }
                let (reg, ty) = self.expression(f, expr, None, false)?;
                Some(Place::Value(reg, ty))
            }
            other => {
                let (reg, ty) = self.expression(f, other, None, false)?;
                Some(Place::Value(reg, ty))
            }
        }
    }

    /// The type of `expr` where it can be told without lowering it.
    fn peek(&self, f: &Fx, expr: &Expression<'_>) -> Option<Type> {
        match expr {
            Expression::ParenthesizedExpression(p) => self.peek(f, &p.expression),
            Expression::TSNonNullExpression(n) => self.peek(f, &n.expression),
            Expression::Identifier(id) => lookup(f, id.name.as_str())
                .map(|l| l.ty)
                .or_else(|| self.constant_named(id.name.as_str()).map(|c| c.ty())),
            Expression::StaticMemberExpression(member)
                if matches!(member.object, Expression::ThisExpression(_)) =>
            {
                self.this_field(member.property.name.as_str())
                    .map(|(_, ty)| ty)
            }
            Expression::ComputedMemberExpression(member) => match self.peek(f, &member.object)? {
                Type::List(element) => Some(*element),
                _ => None,
            },
            Expression::CallExpression(call) => match &call.callee {
                Expression::StaticMemberExpression(member) => {
                    if matches!(member.object, Expression::ThisExpression(_)) {
                        return self
                            .methods
                            .get(member.property.name.as_str())
                            .map(|sig| sig.ret.clone());
                    }
                    match self.peek(f, &member.object)? {
                        Type::Map(_, value) if member.property.name == "get" => Some(*value),
                        _ => None,
                    }
                }
                _ => None,
            },
            _ => None,
        }
    }

    pub(super) fn is_map(&self, f: &Fx, expr: &Expression<'_>) -> bool {
        matches!(self.peek(f, expr), Some(Type::Map(..)))
    }

    /// The place of `base[index]`.
    pub(super) fn element_place(
        &mut self,
        f: &mut Fx,
        base: Place,
        index: &Expression<'_>,
        span: Span,
    ) -> Option<Place> {
        match base.ty().clone() {
            Type::List(element) => {
                let index = self.index(f, index)?;
                Some(Place::Index(Box::new(base), index, *element))
            }
            Type::Tuple(_) => {
                let (reg, ty) = self.read(f, &base);
                let (reg, ty) = self.tuple_item(f, reg, ty, index, span)?;
                Some(Place::Value(reg, ty))
            }
            Type::Map(..) => {
                self.err(
                    span,
                    "a map is read with `map.get(key)` and written with `map.set(key, value)`",
                );
                None
            }
            other => {
                self.err(
                    span,
                    format!("`{}` cannot be indexed with `[..]`", ts_type(&other)),
                );
                None
            }
        }
    }

    fn index(&mut self, f: &mut Fx, expr: &Expression<'_>) -> Option<Reg> {
        let (reg, ty) = self.expression(f, expr, Some(&Type::Int), false)?;
        match ty {
            Type::Int => Some(reg),
            Type::Float => {
                self.err(
                    expr.span(),
                    "an array index is an `int`: declare it `int` or convert with `x as int`",
                );
                None
            }
            other => {
                self.mismatch(expr.span(), &Type::Int, &other);
                None
            }
        }
    }

    fn tuple_item(
        &mut self,
        f: &mut Fx,
        tuple: Reg,
        ty: Type,
        index: &Expression<'_>,
        span: Span,
    ) -> Option<Val> {
        let Type::Tuple(items) = ty else { return None };
        let at = numeric_literal(index).filter(|n| n.fract() == 0.0 && *n >= 0.0);
        let Some(at) = at.filter(|n| (*n as usize) < items.len()) else {
            self.err(
                span,
                format!(
                    "a tuple of {} is indexed with a number from 0 to {}",
                    items.len(),
                    items.len().saturating_sub(1)
                ),
            );
            return None;
        };
        let item = items[at as usize].clone();
        let dst = self.collection(f, CollOp::TupleGet(at as u32), vec![tuple], item.clone());
        Some((dst, item))
    }

    pub(super) fn collection(&mut self, f: &mut Fx, op: CollOp, args: Vec<Reg>, ty: Type) -> Reg {
        let dst = self.new_reg(f, ty);
        self.emit(f, Instr::Collection { op, dst, args });
        dst
    }

    /// The value at `place`.
    pub(super) fn read(&mut self, f: &mut Fx, place: &Place) -> Val {
        match place {
            Place::Local(reg, ty) | Place::Value(reg, ty) => (*reg, ty.clone()),
            Place::Field(var, ty) => (self.load_var(f, *var), ty.clone()),
            Place::Index(base, index, ty) => {
                let (list, _) = self.read(f, base);
                let dst = self.collection(f, CollOp::ListGet, vec![list, *index], ty.clone());
                (dst, ty.clone())
            }
            Place::Entry(base, key, ty) => {
                let (map, _) = self.read(f, base);
                let dst = self.collection(f, CollOp::MapGet, vec![map, *key], ty.clone());
                (dst, ty.clone())
            }
        }
    }

    /// Store `src` at `place`.
    pub(super) fn write(&mut self, f: &mut Fx, place: &Place, src: Reg) {
        match place {
            Place::Local(reg, _) => {
                if *reg != src {
                    self.emit(f, Instr::Move { dst: *reg, src });
                }
            }
            Place::Field(var, _) => self.store_var(f, *var, src),
            Place::Index(base, index, _) => {
                let (list, ty) = self.read(f, base);
                let dst = self.collection(f, CollOp::ListSet, vec![list, *index, src], ty);
                self.write(f, base, dst);
            }
            Place::Entry(base, key, _) => {
                let (map, ty) = self.read(f, base);
                let dst = self.collection(f, CollOp::MapSet, vec![map, *key, src], ty);
                self.write(f, base, dst);
            }
            Place::Value(..) => {}
        }
    }

    /// Whether the collection at `place` may be changed; if not, why.
    pub(super) fn may_change(&mut self, f: &Fx, place: &Place, span: Span) -> bool {
        if matches!(place, Place::Value(..)) {
            self.err(
                span,
                "this array or map is a constant or is not stored anywhere, so it cannot be changed: put a copy (`[...x]`) in a variable or a field first",
            );
            return false;
        }
        match place.root_local().and_then(|reg| f.shared.get(&reg)) {
            Some(why) => {
                let message = format!(
                    "arrays and maps are copied in script classes, and {why}: changing it would not change the other. \
                     Change the original, or copy it on purpose first with `[...x]` or `new Map(x)`"
                );
                self.err(span, message);
                false
            }
            None => true,
        }
    }

    /// `value` was stored in another variable, field or element: a later
    /// change to the variable it came from would not reach the copy.
    pub(super) fn stored_from(&mut self, f: &mut Fx, value: &Expression<'_>) {
        if let Expression::Identifier(id) = value {
            if let Some(local) = lookup(f, id.name.as_str()) {
                if is_collection(&local.ty) {
                    f.shared
                        .entry(local.reg)
                        .or_insert("this one was stored somewhere else");
                }
            }
        }
    }

    /// Whether `value` reads a collection that lives somewhere already, rather
    /// than making one.
    pub(super) fn is_copy(&self, value: &Expression<'_>) -> bool {
        match value {
            Expression::ParenthesizedExpression(p) => self.is_copy(&p.expression),
            Expression::TSNonNullExpression(n) => self.is_copy(&n.expression),
            Expression::Identifier(_)
            | Expression::StaticMemberExpression(_)
            | Expression::ComputedMemberExpression(_) => true,
            Expression::ConditionalExpression(c) => {
                self.is_copy(&c.consequent) || self.is_copy(&c.alternate)
            }
            Expression::CallExpression(call) => matches!(
                &call.callee,
                Expression::StaticMemberExpression(m) if m.property.name == "get"
            ),
            _ => false,
        }
    }

    /// `expr`, which must be a `ty`.
    pub(super) fn typed(&mut self, f: &mut Fx, expr: &Expression<'_>, ty: &Type) -> Option<Reg> {
        let (reg, found) = self.expression(f, expr, Some(ty), false)?;
        if found == *ty {
            Some(reg)
        } else {
            self.mismatch(expr.span(), ty, &found);
            None
        }
    }

    // ---- literals --------------------------------------------------------------

    pub(super) fn array_literal(
        &mut self,
        f: &mut Fx,
        array: &ArrayExpression<'_>,
        expected: Option<&Type>,
    ) -> Option<Val> {
        // `[...x]` is a copy of `x`.
        if let [ArrayExpressionElement::SpreadElement(spread)] = array.elements.as_slice() {
            return self.copy_of(f, &spread.argument);
        }
        let mut items = Vec::new();
        for element in &array.elements {
            let Some(item) = element.as_expression() else {
                self.err(
                    element.span(),
                    "only `[...x]` can spread, and holes are not supported: add the elements with `push`",
                );
                return None;
            };
            items.push(item);
        }
        if let Some(Type::Tuple(types)) = expected {
            if types.len() == items.len() {
                let mut regs = Vec::new();
                for (item, ty) in items.iter().zip(types) {
                    regs.push(self.typed(f, item, ty)?);
                    self.stored_from(f, item);
                }
                let ty = Type::Tuple(types.clone());
                let dst = self.collection(f, CollOp::MakeTuple, regs, ty.clone());
                return Some((dst, ty));
            }
        }
        let mut element = match expected {
            Some(Type::List(element)) => Some((**element).clone()),
            _ => fraction_among(&items).then_some(Type::Float),
        };
        let mut regs = Vec::new();
        for item in items {
            let (reg, ty) = self.expression(f, item, element.as_ref(), false)?;
            match &element {
                Some(element) if *element != ty => {
                    self.mismatch(item.span(), element, &ty);
                    return None;
                }
                Some(_) => {}
                None => element = Some(ty),
            }
            self.stored_from(f, item);
            regs.push(reg);
        }
        let Some(element) = element else {
            self.err(
                array.span,
                "an empty array needs a type: `const items: int[] = []`",
            );
            return None;
        };
        let ty = Type::list(element);
        let dst = self.collection(f, CollOp::MakeList, regs, ty.clone());
        Some((dst, ty))
    }

    /// A new register holding the collection `expr` (`[...x]`, `Array.from(x)`,
    /// `new Map(x)`): `expr` may be `map.keys()` or `map.values()`.
    pub(super) fn copy_of(&mut self, f: &mut Fx, expr: &Expression<'_>) -> Option<Val> {
        let (reg, ty) = match self.map_view(f, expr) {
            Some((view, map)) => self.view_list(f, view, map)?,
            None => self.expression(f, expr, None, false)?,
        };
        if !is_collection(&ty) {
            self.err(
                expr.span(),
                format!(
                    "only an array or a map can be copied, not a `{}`",
                    ts_type(&ty)
                ),
            );
            return None;
        }
        let dst = self.new_reg(f, ty.clone());
        self.emit(f, Instr::Move { dst, src: reg });
        Some((dst, ty))
    }

    /// `new Map(..)`.
    pub(super) fn new_expression(
        &mut self,
        f: &mut Fx,
        new: &NewExpression<'_>,
        expected: Option<&Type>,
    ) -> Option<Val> {
        if !matches!(&new.callee, Expression::Identifier(i) if i.name == "Map") {
            self.err(
                new.span,
                "only `new Map()` can be constructed: arrays are written `[..]` and value types `Type.new_(..)`",
            );
            return None;
        }
        let mut types = match &new.type_arguments {
            Some(arguments) => {
                let names: Vec<_> = arguments.params.iter().collect();
                let [key, value] = names[..] else {
                    self.err(new.span, "`Map` takes a key and a value type");
                    return None;
                };
                let key = self.resolve_type(key)?;
                let value = self.resolve_type(value)?;
                Some((key, value))
            }
            None => match expected {
                Some(Type::Map(key, value)) => Some(((**key).clone(), (**value).clone())),
                _ => None,
            },
        };
        let entries = match new.arguments.as_slice() {
            [] => Vec::new(),
            [Argument::ArrayExpression(array)] => {
                let mut entries = Vec::new();
                for element in &array.elements {
                    match element {
                        ArrayExpressionElement::ArrayExpression(pair)
                            if pair.elements.len() == 2 =>
                        {
                            match (
                                pair.elements[0].as_expression(),
                                pair.elements[1].as_expression(),
                            ) {
                                (Some(key), Some(value)) => entries.push((key, value)),
                                _ => {
                                    self.err(pair.span, "an entry is `[key, value]`");
                                    return None;
                                }
                            }
                        }
                        other => {
                            self.err(other.span(), "an entry is `[key, value]`");
                            return None;
                        }
                    }
                }
                entries
            }
            [other] => {
                let other = other.as_expression()?;
                let (reg, ty) = self.copy_of(f, other)?;
                return match ty {
                    Type::Map(..) => Some((reg, ty)),
                    _ => {
                        self.err(other.span(), "`new Map(x)` copies a map");
                        None
                    }
                };
            }
            _ => {
                self.err(new.span, "`new Map` takes at most one argument");
                return None;
            }
        };
        if types.is_none() {
            if let Some((key, value)) = entries.first() {
                let key = self.expression(f, key, None, false)?.1;
                let value = self.expression(f, value, None, false)?.1;
                types = Some((key, value));
            }
        }
        let Some((key, value)) = types else {
            self.err(
                new.span,
                "an empty map needs types: `new Map<string, int>()`",
            );
            return None;
        };
        if !key.is_key() {
            self.err(new.span, "a map key must be boolean, int or string");
            return None;
        }
        let mut regs = Vec::new();
        for (entry_key, entry_value) in entries {
            regs.push(self.typed(f, entry_key, &key)?);
            regs.push(self.typed(f, entry_value, &value)?);
            self.stored_from(f, entry_value);
        }
        let ty = Type::map(key, value);
        let dst = self.collection(f, CollOp::MakeMap, regs, ty.clone());
        Some((dst, ty))
    }

    // ---- members and methods ---------------------------------------------------

    /// `x.length` of an array and `x.size` of a map; `None` if `x` is neither.
    pub(super) fn collection_property(
        &mut self,
        f: &mut Fx,
        reg: Reg,
        ty: &Type,
        name: &str,
        span: Span,
    ) -> Option<Option<Val>> {
        let op = match (ty, name) {
            (Type::List(_), "length") => CollOp::ListLen,
            (Type::Map(..), "size") => CollOp::MapLen,
            (Type::List(_), _) => {
                self.no_member(span, "an array", name, ARRAY_MEMBERS);
                return Some(None);
            }
            (Type::Map(..), _) => {
                self.no_member(span, "a map", name, MAP_MEMBERS);
                return Some(None);
            }
            _ => return None,
        };
        let dst = self.collection(f, op, vec![reg], Type::Int);
        Some(Some((dst, Type::Int)))
    }

    fn no_member(&mut self, span: Span, what: &str, name: &str, members: &[&str]) {
        let message = if CALLBACK_METHODS.contains(&name) {
            format!("`{name}` takes a function, which script classes do not have: use a `for (const x of items)` loop")
        } else {
            let listed = members
                .iter()
                .map(|m| format!("`{m}`"))
                .collect::<Vec<_>>()
                .join(", ");
            format!(
                "{what} has no `{name}`{}: it has {listed}",
                crate::suggest::meant(name, members.iter().copied())
            )
        };
        self.err(span, message);
    }

    /// A method of the array or map at `place`.
    pub(super) fn collection_method(
        &mut self,
        f: &mut Fx,
        place: Place,
        name: &str,
        args: &[&Expression<'_>],
        span: Span,
        statement: bool,
    ) -> Option<Val> {
        match place.ty().clone() {
            Type::List(element) => {
                self.array_method(f, place, *element, name, args, span, statement)
            }
            Type::Map(key, value) => self.map_method(f, place, *key, *value, name, args, span),
            _ => None,
        }
    }

    fn count(&mut self, span: Span, name: &str, args: &[&Expression<'_>], n: usize) -> Option<()> {
        if args.len() == n {
            return Some(());
        }
        self.err(
            span,
            format!("`{name}` takes {n} argument(s), got {}", args.len()),
        );
        None
    }

    #[expect(clippy::too_many_arguments)]
    fn array_method(
        &mut self,
        f: &mut Fx,
        place: Place,
        element: Type,
        name: &str,
        args: &[&Expression<'_>],
        span: Span,
        statement: bool,
    ) -> Option<Val> {
        let ty = place.ty().clone();
        let changes = matches!(name, "push" | "pop" | "shift" | "unshift" | "splice");
        if changes && !self.may_change(f, &place, span) {
            return None;
        }
        match name {
            "push" | "unshift" => {
                self.count(span, name, args, 1)?;
                let item = self.typed(f, args[0], &element)?;
                self.stored_from(f, args[0]);
                let (list, _) = self.read(f, &place);
                let new = if name == "push" {
                    self.collection(f, CollOp::ListPush, vec![list, item], ty.clone())
                } else {
                    let (zero, _) = self.constant(f, Constant::Int(0), Type::Int);
                    self.collection(f, CollOp::ListInsert, vec![list, zero, item], ty.clone())
                };
                self.write(f, &place, new);
                if statement {
                    return Some((0, Type::Unit));
                }
                let length = self.collection(f, CollOp::ListLen, vec![new], Type::Int);
                Some((length, Type::Int))
            }
            "pop" | "shift" => {
                self.count(span, name, args, 0)?;
                let (list, _) = self.read(f, &place);
                let index = if name == "shift" {
                    self.constant(f, Constant::Int(0), Type::Int).0
                } else {
                    let length = self.collection(f, CollOp::ListLen, vec![list], Type::Int);
                    let (one, _) = self.constant(f, Constant::Int(1), Type::Int);
                    let last = self.new_reg(f, Type::Int);
                    self.emit(
                        f,
                        Instr::Binary {
                            op: BinOp::Sub,
                            dst: last,
                            a: length,
                            b: one,
                        },
                    );
                    last
                };
                let item = self.collection(f, CollOp::ListGet, vec![list, index], element.clone());
                let new = self.collection(f, CollOp::ListRemove, vec![list, index], ty);
                self.write(f, &place, new);
                Some((item, element))
            }
            "splice" => {
                let removed = args.get(1).and_then(|a| numeric_literal(a));
                let supported = statement
                    && matches!((args.len(), removed), (2, Some(1.0)) | (3, Some(0.0 | 1.0)));
                if !supported {
                    self.err(
                        span,
                        "`splice` is used to remove one element (`splice(i, 1)`), insert one (`splice(i, 0, x)`) or replace one (`splice(i, 1, x)`), without using what it returns",
                    );
                    return None;
                }
                let index = self.index(f, args[0])?;
                let item = match args.get(2) {
                    Some(value) => {
                        let item = self.typed(f, value, &element)?;
                        self.stored_from(f, value);
                        Some(item)
                    }
                    None => None,
                };
                let (list, _) = self.read(f, &place);
                let new = match (item, removed) {
                    (None, _) => self.collection(f, CollOp::ListRemove, vec![list, index], ty),
                    (Some(item), Some(0.0)) => {
                        self.collection(f, CollOp::ListInsert, vec![list, index, item], ty)
                    }
                    (Some(item), _) => {
                        self.collection(f, CollOp::ListSet, vec![list, index, item], ty)
                    }
                };
                self.write(f, &place, new);
                Some((0, Type::Unit))
            }
            "includes" | "indexOf" => {
                self.count(span, name, args, 1)?;
                if pulsar_script_vm::module_builder::binary_result(BinOp::Eq, &element).is_none() {
                    self.err(
                        span,
                        format!(
                            "`{name}` cannot compare `{}` values: compare them in a loop",
                            ts_type(&element)
                        ),
                    );
                    return None;
                }
                let wanted = self.typed(f, args[0], &element)?;
                let (list, _) = self.read(f, &place);
                let found = self.find(f, list, element, wanted);
                if name == "indexOf" {
                    return Some((found, Type::Int));
                }
                let (zero, _) = self.constant(f, Constant::Int(0), Type::Int);
                let dst = self.new_reg(f, Type::Bool);
                self.emit(
                    f,
                    Instr::Binary {
                        op: BinOp::Ge,
                        dst,
                        a: found,
                        b: zero,
                    },
                );
                Some((dst, Type::Bool))
            }
            _ => {
                self.no_member(span, "an array", name, ARRAY_MEMBERS);
                None
            }
        }
    }

    /// The position of the first `wanted` in `list`, or -1.
    fn find(&mut self, f: &mut Fx, list: Reg, element: Type, wanted: Reg) -> Reg {
        let (result, _) = self.constant(f, Constant::Int(-1), Type::Int);
        let (top, end, index, item) = self.open_loop(f, list, element);
        let same = self.new_reg(f, Type::Bool);
        self.emit(
            f,
            Instr::Binary {
                op: BinOp::Eq,
                dst: same,
                a: item,
                b: wanted,
            },
        );
        let (hit, next) = (f.b.new_label(), f.b.new_label());
        f.b.branch(same, hit, next);
        f.b.bind(hit);
        self.emit(
            f,
            Instr::Move {
                dst: result,
                src: index,
            },
        );
        f.b.jump(end);
        f.b.bind(next);
        self.step(f, index);
        f.b.jump(top);
        f.b.bind(end);
        result
    }

    /// Start a loop over `list`: the labels of its top and its end, and the
    /// registers of the position and the element. The body is emitted next,
    /// then [`Self::step`] and a jump to the top.
    fn open_loop(
        &mut self,
        f: &mut Fx,
        list: Reg,
        element: Type,
    ) -> (
        pulsar_script_vm::module_builder::Label,
        pulsar_script_vm::module_builder::Label,
        Reg,
        Reg,
    ) {
        let index = self.new_reg(f, Type::Int);
        let (zero, _) = self.constant(f, Constant::Int(0), Type::Int);
        self.emit(
            f,
            Instr::Move {
                dst: index,
                src: zero,
            },
        );
        let top = f.b.label_here();
        let length = self.collection(f, CollOp::ListLen, vec![list], Type::Int);
        let more = self.new_reg(f, Type::Bool);
        self.emit(
            f,
            Instr::Binary {
                op: BinOp::Lt,
                dst: more,
                a: index,
                b: length,
            },
        );
        let (body, end) = (f.b.new_label(), f.b.new_label());
        f.b.branch(more, body, end);
        f.b.bind(body);
        let item = self.collection(f, CollOp::ListGet, vec![list, index], element);
        (top, end, index, item)
    }

    fn step(&mut self, f: &mut Fx, index: Reg) {
        let (one, _) = self.constant(f, Constant::Int(1), Type::Int);
        self.emit(
            f,
            Instr::Binary {
                op: BinOp::Add,
                dst: index,
                a: index,
                b: one,
            },
        );
    }

    #[expect(clippy::too_many_arguments)]
    fn map_method(
        &mut self,
        f: &mut Fx,
        place: Place,
        key_type: Type,
        value_type: Type,
        name: &str,
        args: &[&Expression<'_>],
        span: Span,
    ) -> Option<Val> {
        let ty = place.ty().clone();
        if matches!(name, "set" | "delete" | "clear") && !self.may_change(f, &place, span) {
            return None;
        }
        match name {
            "get" => {
                self.count(span, name, args, 1)?;
                let key = self.typed(f, args[0], &key_type)?;
                let (map, _) = self.read(f, &place);
                let dst = self.collection(f, CollOp::MapGet, vec![map, key], value_type.clone());
                Some((dst, value_type))
            }
            "has" => {
                self.count(span, name, args, 1)?;
                let key = self.typed(f, args[0], &key_type)?;
                let (map, _) = self.read(f, &place);
                let dst = self.collection(f, CollOp::MapHas, vec![map, key], Type::Bool);
                Some((dst, Type::Bool))
            }
            "set" => {
                self.count(span, name, args, 2)?;
                let key = self.typed(f, args[0], &key_type)?;
                let value = self.typed(f, args[1], &value_type)?;
                self.stored_from(f, args[1]);
                let (map, _) = self.read(f, &place);
                let new = self.collection(f, CollOp::MapSet, vec![map, key, value], ty);
                self.write(f, &place, new);
                Some((0, Type::Unit))
            }
            "delete" => {
                self.count(span, name, args, 1)?;
                let key = self.typed(f, args[0], &key_type)?;
                let (map, _) = self.read(f, &place);
                let had = self.collection(f, CollOp::MapHas, vec![map, key], Type::Bool);
                let new = self.collection(f, CollOp::MapRemove, vec![map, key], ty);
                self.write(f, &place, new);
                Some((had, Type::Bool))
            }
            "clear" => {
                self.count(span, name, args, 0)?;
                let new = self.collection(f, CollOp::MakeMap, Vec::new(), ty);
                self.write(f, &place, new);
                Some((0, Type::Unit))
            }
            "keys" | "values" | "entries" => {
                self.err(
                    span,
                    format!("`{name}()` is used in `for (.. of map.{name}())`, `[...map.{name}()]` or `Array.from(map.{name}())`"),
                );
                None
            }
            _ => {
                self.no_member(span, "a map", name, MAP_MEMBERS);
                None
            }
        }
    }

    // ---- iteration -------------------------------------------------------------

    /// `map.keys()` or `map.values()`: which, and the map.
    fn map_view<'e, 'a>(
        &self,
        f: &Fx,
        expr: &'e Expression<'a>,
    ) -> Option<(&'static str, &'e Expression<'a>)> {
        let Expression::CallExpression(call) = expr else {
            return None;
        };
        let Expression::StaticMemberExpression(member) = &call.callee else {
            return None;
        };
        let view = match member.property.name.as_str() {
            "keys" => "keys",
            "values" => "values",
            "entries" => "entries",
            _ => return None,
        };
        (call.arguments.is_empty() && self.is_map(f, &member.object))
            .then_some((view, &member.object))
    }

    /// The array of a map's keys, or of its values, in key order.
    fn view_list(&mut self, f: &mut Fx, view: &str, map: &Expression<'_>) -> Option<Val> {
        let (map_reg, ty) = self.expression(f, map, None, false)?;
        let Type::Map(key, value) = ty else {
            return None;
        };
        let keys = self.collection(
            f,
            CollOp::MapKeys,
            vec![map_reg],
            Type::list((*key).clone()),
        );
        match view {
            "keys" => Some((keys, Type::list(*key))),
            "values" => {
                let ty = Type::list((*value).clone());
                let values = self.collection(f, CollOp::MakeList, Vec::new(), ty.clone());
                let (top, end, index, item) = self.open_loop(f, keys, *key);
                let found = self.collection(f, CollOp::MapGet, vec![map_reg, item], *value);
                self.emit(
                    f,
                    Instr::Collection {
                        op: CollOp::ListPush,
                        dst: values,
                        args: vec![values, found],
                    },
                );
                self.step(f, index);
                f.b.jump(top);
                f.b.bind(end);
                Some((values, ty))
            }
            _ => {
                self.err(
                    map.span(),
                    "`entries()` is used as `for (const [key, value] of map)`",
                );
                None
            }
        }
    }

    /// `for (const x of array)`, `for (const k of map.keys())` and
    /// `for (const [k, v] of map)`. The loop goes over the collection as it was
    /// when the loop started.
    pub(super) fn for_of(&mut self, f: &mut Fx, s: &ForOfStatement<'_>) {
        if s.r#await {
            self.unsupported(s.span, "`for await`");
            return;
        }
        let pattern = match &s.left {
            ForStatementLeft::VariableDeclaration(d)
                if !d.kind.is_var() && d.declarations.len() == 1 =>
            {
                &d.declarations[0].id
            }
            other => {
                self.err(other.span(), "write the loop as `for (const x of items)`");
                return;
            }
        };
        // `for (const [k, v] of map)` and `of map.entries()`.
        let pair = match pattern {
            BindingPattern::ArrayPattern(array) if array.rest.is_none() => {
                match array.elements.as_slice() {
                    [ArrayPatternElement::BindingIdentifier(k), ArrayPatternElement::BindingIdentifier(v)] => {
                        Some((k.name.as_str(), v.name.as_str()))
                    }
                    _ => None,
                }
            }
            _ => None,
        };
        let source = match self.map_view(f, &s.right) {
            Some(("entries", map)) => map,
            Some((view, map)) => {
                let Some((list, ty)) = self.view_list(f, view, map) else {
                    return;
                };
                self.loop_over(f, s, pattern, list, ty);
                return;
            }
            None => &s.right,
        };
        let Some((reg, ty)) = self.expression(f, source, None, false) else {
            return;
        };
        if let Type::Map(key, value) = &ty {
            let Some((k, v)) = pair else {
                self.err(
                    s.right.span(),
                    "go over a map as `for (const [key, value] of map)`, or over `map.keys()` or `map.values()`",
                );
                return;
            };
            let map = self.new_reg(f, ty.clone());
            self.emit(f, Instr::Move { dst: map, src: reg });
            let keys = self.collection(f, CollOp::MapKeys, vec![map], Type::list((**key).clone()));
            f.b.push_scope();
            let (top, end, index, item) = self.open_loop(f, keys, (**key).clone());
            let found = self.collection(f, CollOp::MapGet, vec![map, item], (**value).clone());
            f.b.bind_local(k.to_owned(), item, (**key).clone(), false);
            f.b.bind_local(v.to_owned(), found, (**value).clone(), false);
            self.mark_element(f, found, value);
            self.close_loop(f, s, top, end, index);
            return;
        }
        // A copy, so that the body changing the source does not change the loop.
        let list = self.new_reg(f, ty.clone());
        self.emit(
            f,
            Instr::Move {
                dst: list,
                src: reg,
            },
        );
        self.loop_over(f, s, pattern, list, ty);
    }

    fn loop_over(
        &mut self,
        f: &mut Fx,
        s: &ForOfStatement<'_>,
        pattern: &BindingPattern<'_>,
        list: Reg,
        ty: Type,
    ) {
        let Type::List(element) = ty else {
            self.err(
                s.right.span(),
                format!(
                    "`for .. of` goes over an array or a map, not a `{}`",
                    ts_type(&ty)
                ),
            );
            return;
        };
        let BindingPattern::BindingIdentifier(id) = pattern else {
            self.err(s.span, "write the loop as `for (const x of items)`");
            return;
        };
        f.b.push_scope();
        let (top, end, index, item) = self.open_loop(f, list, (*element).clone());
        f.b.bind_local(id.name.as_str().to_owned(), item, (*element).clone(), false);
        self.mark_element(f, item, &element);
        self.close_loop(f, s, top, end, index);
    }

    fn mark_element(&mut self, f: &mut Fx, reg: Reg, ty: &Type) {
        if is_collection(ty) {
            f.shared
                .insert(reg, "this is the loop's copy of an element");
        }
    }

    fn close_loop(
        &mut self,
        f: &mut Fx,
        s: &ForOfStatement<'_>,
        top: pulsar_script_vm::module_builder::Label,
        end: pulsar_script_vm::module_builder::Label,
        index: Reg,
    ) {
        let update = f.b.new_label();
        f.b.enter_loop(end, update);
        self.scoped(f, &s.body);
        f.b.exit_loop();
        f.b.bind(update);
        self.step(f, index);
        f.b.jump(top);
        f.b.bind(end);
        f.b.pop_scope();
    }

    /// `map.get(key) ?? fallback`.
    pub(super) fn coalesce(
        &mut self,
        f: &mut Fx,
        left: &Expression<'_>,
        right: &Expression<'_>,
        span: Span,
    ) -> Option<Val> {
        let found = match left {
            Expression::CallExpression(call) => match &call.callee {
                Expression::StaticMemberExpression(member)
                    if member.property.name == "get"
                        && call.arguments.len() == 1
                        && self.is_map(f, &member.object) =>
                {
                    Some((&member.object, call.arguments[0].as_expression()?))
                }
                _ => None,
            },
            _ => None,
        };
        let Some((map, key)) = found else {
            self.err(span, "`??` is only supported as `map.get(key) ?? fallback`");
            return None;
        };
        let (map, ty) = self.expression(f, map, None, false)?;
        let Type::Map(key_type, value) = ty else {
            return None;
        };
        let key = self.typed(f, key, &key_type)?;
        let has = self.collection(f, CollOp::MapHas, vec![map, key], Type::Bool);
        let result = self.new_reg(f, (*value).clone());
        let (then, otherwise, end) = (f.b.new_label(), f.b.new_label(), f.b.new_label());
        f.b.branch(has, then, otherwise);
        f.b.bind(then);
        self.emit(
            f,
            Instr::Collection {
                op: CollOp::MapGet,
                dst: result,
                args: vec![map, key],
            },
        );
        f.b.jump(end);
        f.b.bind(otherwise);
        let fallback = self.typed(f, right, &value)?;
        self.emit(
            f,
            Instr::Move {
                dst: result,
                src: fallback,
            },
        );
        f.b.bind(end);
        Some((result, *value))
    }
}

/// Whether any of `items` is a number literal with a fraction, which makes an
/// array of literals an array of `number`.
pub(super) fn fraction_among(items: &[&Expression<'_>]) -> bool {
    items
        .iter()
        .any(|item| numeric_literal(item).is_some_and(|n| n.fract() != 0.0))
}
