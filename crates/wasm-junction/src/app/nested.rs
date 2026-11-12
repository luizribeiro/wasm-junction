use crate::Val;

/// Visits each value that lists, tuples, records, variants, options and results contain.
pub(super) fn try_for_each_leaf_mut<E>(
    values: &mut [Val],
    visit: &mut impl FnMut(&mut Val) -> Result<(), E>,
) -> Result<(), E> {
    for value in values {
        match value {
            Val::List(values) | Val::Tuple(values) => try_for_each_leaf_mut(values, visit)?,
            Val::Record(fields) => {
                for (_, value) in fields {
                    try_for_each_leaf_mut(std::slice::from_mut(value), visit)?;
                }
            }
            Val::Variant { value, .. } | Val::Option(value) => {
                if let Some(value) = value {
                    try_for_each_leaf_mut(std::slice::from_mut(value), visit)?;
                }
            }
            Val::Result(result) => {
                if let Some(value) = result
                    .as_mut()
                    .map_or_else(|error| error.as_deref_mut(), |ok| ok.as_deref_mut())
                {
                    try_for_each_leaf_mut(std::slice::from_mut(value), visit)?;
                }
            }
            leaf => visit(leaf)?,
        }
    }
    Ok(())
}

/// Returns the first contained value, at any depth, that satisfies `predicate`.
pub(super) fn find_leaf<'a>(
    values: &'a [Val],
    predicate: &impl Fn(&Val) -> bool,
) -> Option<&'a Val> {
    values.iter().find_map(|value| match value {
        Val::List(values) | Val::Tuple(values) => find_leaf(values, predicate),
        Val::Record(fields) => fields
            .iter()
            .find_map(|(_, value)| find_leaf(std::slice::from_ref(value), predicate)),
        Val::Variant { value, .. } | Val::Option(value) => value
            .as_deref()
            .and_then(|value| find_leaf(std::slice::from_ref(value), predicate)),
        Val::Result(result) => result
            .as_ref()
            .map_or_else(|error| error.as_deref(), |ok| ok.as_deref())
            .and_then(|value| find_leaf(std::slice::from_ref(value), predicate)),
        leaf => predicate(leaf).then_some(leaf),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nested(count: u32) -> Vec<Val> {
        vec![Val::Record(vec![(
            String::from("drafts"),
            Val::List(vec![Val::Tuple(vec![Val::Option(Some(Box::new(
                Val::Variant {
                    case: String::from("rejected"),
                    value: Some(Box::new(Val::Result(Err(Some(Box::new(Val::U32(count))))))),
                },
            )))])]),
        )])]
    }

    #[test]
    fn visiting_reaches_leaves_inside_every_container() {
        let mut values = nested(2);

        try_for_each_leaf_mut(&mut values, &mut |value| {
            if let Val::U32(count) = value {
                *count += 1;
            }
            Ok::<(), ()>(())
        })
        .unwrap();

        assert_eq!(values, nested(3));
    }

    #[test]
    fn searching_finds_leaves_inside_every_container() {
        let values = nested(3);

        assert_eq!(
            find_leaf(&values, &|value| matches!(value, Val::U32(_))),
            Some(&Val::U32(3))
        );
        assert_eq!(
            find_leaf(&values, &|value| matches!(value, Val::Bool(_))),
            None
        );
    }
}
