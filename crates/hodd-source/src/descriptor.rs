//! Inheritance marks in self-relative security descriptors.
//!
//! Descriptors written without automatic inheritance say nothing of it on disk: no entry is
//! marked inherited, and the DACL is not marked protected. Windows works the marks out when the
//! descriptor is read, but was seen to leave them out when label, attribute and scope parts are
//! read along with it and the SACL is marked auto-inherited. Without the marks a restore takes
//! the entries for explicit ones and adds those of the folder it restores into.
//!
//! So the DACL is read a second time without those parts, and [`with_inheritance`] copies the
//! marks over. Windows also puts explicit entries before inherited ones when it works the marks
//! out, so the order comes from that read too. Portable, so that it is tested on Linux.

use crate::le_cursor::LeCursor;

/// The fixed part, before the owner, group and lists it points to.
const HEADER_LEN: usize = 20;
/// Where the control word is in the descriptor.
const CONTROL_AT: usize = 2;
const SE_DACL_PRESENT: u16 = 0x0004;
const SE_SACL_PRESENT: u16 = 0x0010;
const SE_DACL_AUTO_INHERITED: u16 = 0x0400;
const SE_DACL_PROTECTED: u16 = 0x1000;
const SE_SELF_RELATIVE: u16 = 0x8000;
/// What the control word says of the DACL's inheritance.
const DACL_MARKS: u16 = SE_DACL_AUTO_INHERITED | SE_DACL_PROTECTED;

const ACL_HEADER_LEN: usize = 8;
/// Where the flags are in an access control entry.
const ACE_FLAGS_AT: usize = 1;
const INHERITED_ACE: u8 = 0x10;
const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
const ACCESS_DENIED_ACE_TYPE: u8 = 1;

const MALFORMED: &str = "malformed security descriptor";
const DACL_DIFFERS: &str = "two reads differ in the DACL";

#[derive(Debug, PartialEq, Eq)]
enum Dacl<'a> {
    Absent,
    /// Present without a list: everyone has full access.
    Null,
    Entries(Vec<Ace<'a>>),
}

#[derive(Debug, PartialEq, Eq)]
struct Ace<'a> {
    /// Its offset in the descriptor.
    at: usize,
    bytes: &'a [u8],
}

impl Ace<'_> {
    fn flags(&self) -> u8 {
        self.bytes[ACE_FLAGS_AT]
    }

    fn inherited(&self) -> bool {
        self.flags() & INHERITED_ACE != 0
    }

    /// What it says, its mark aside.
    fn unmarked(&self) -> Vec<u8> {
        let mut bytes = self.bytes.to_vec();
        bytes[ACE_FLAGS_AT] &= !INHERITED_ACE;
        bytes
    }

    /// Whether it can trade places with `next`, the entry after it, without a change to what the
    /// list allows. An allowing and a denying entry cannot, and other types are not judged.
    fn commutes(&self, next: &Self) -> bool {
        let kind = self.bytes[0];
        kind == next.bytes[0] && matches!(kind, ACCESS_ALLOWED_ACE_TYPE | ACCESS_DENIED_ACE_TYPE)
    }
}

/// The entries of a DACL in an order that is the same for all orders with the same effect.
/// Of equal entries the unmarked come first, so that two lists compared pair by pair show a lost
/// mark exactly if fewer of them are marked.
fn sorted<'a, 'b>(entries: &'b [Ace<'a>]) -> Vec<&'b Ace<'a>> {
    let mut sorted: Vec<_> = entries.iter().collect();
    for run in sorted.chunk_by_mut(|a, b| a.commutes(b)) {
        run.sort_by_cached_key(|ace| (ace.unmarked(), ace.inherited()));
    }
    sorted
}

#[derive(Debug)]
struct Descriptor<'a> {
    control: u16,
    owner: Option<&'a [u8]>,
    group: Option<&'a [u8]>,
    dacl: Dacl<'a>,
}

impl<'a> Descriptor<'a> {
    fn parse(bytes: &'a [u8]) -> Option<Self> {
        let mut header = LeCursor::new(bytes);
        _ = header.take(CONTROL_AT)?;
        let control = header.u16()?;
        if control & SE_SELF_RELATIVE == 0 {
            return None;
        }
        let mut offset = || usize::try_from(header.u32()?).ok();
        let (owner_at, group_at, sacl_at, dacl_at) = (offset()?, offset()?, offset()?, offset()?);
        let owner = sid(bytes, owner_at)?;
        let group = sid(bytes, group_at)?;
        let dacl = match dacl_at {
            _ if control & SE_DACL_PRESENT == 0 => Dacl::Absent,
            0 => Dacl::Null,
            at => {
                let list = acl(bytes, at)?;
                let sacl = match sacl_at {
                    _ if control & SE_SACL_PRESENT == 0 => 0,
                    0 => 0,
                    at => acl(bytes, at)?.len(),
                };
                // The DACL is changed in place, so nothing else may share its bytes.
                let shared = [
                    (0, HEADER_LEN),
                    (owner_at, owner.map_or(0, <[u8]>::len)),
                    (group_at, group.map_or(0, <[u8]>::len)),
                    (sacl_at, sacl),
                ]
                .iter()
                .any(|&(other, len)| other < at + list.len() && at < other + len);
                if shared {
                    return None;
                }
                Dacl::Entries(entries(list, at)?)
            }
        };
        Some(Self {
            control,
            owner,
            group,
            dacl,
        })
    }
}

/// The SID at an offset, where 0 stands for none. The outer `None` is a malformed one.
#[allow(clippy::option_option, reason = "no SID and a malformed one differ")]
fn sid(bytes: &[u8], at: usize) -> Option<Option<&[u8]>> {
    if at == 0 {
        return Some(None);
    }
    let sid = bytes.get(at..)?;
    let sub_authorities = usize::from(*sid.get(1)?);
    Some(Some(sid.get(..8 + 4 * sub_authorities)?))
}

/// The access control list at an offset, all of the size it states.
fn acl(bytes: &[u8], at: usize) -> Option<&[u8]> {
    let list = bytes.get(at..)?;
    let mut header = LeCursor::new(list);
    _ = header.u16()?;
    let size = usize::from(header.u16()?);
    if size < ACL_HEADER_LEN {
        return None;
    }
    list.get(..size)
}

/// The entries of an access control list that is at `at` in the descriptor.
fn entries(list: &[u8], at: usize) -> Option<Vec<Ace<'_>>> {
    let mut header = LeCursor::new(list);
    _ = header.u32()?;
    let count = header.u16()?;
    let mut next = ACL_HEADER_LEN;
    (0..count)
        .map(|_| {
            let rest = list.get(next..)?;
            let mut ace = LeCursor::new(rest);
            _ = ace.u16()?;
            let len = usize::from(ace.u16()?);
            if len < 4 {
                return None;
            }
            let ace = Ace {
                at: at + next,
                bytes: rest.get(..len)?,
            };
            next += len;
            Some(ace)
        })
        .collect()
}

/// `full` with the inheritance marks that `resolved`, a read of the same object's owner, group
/// and DACL alone, has beyond it, and with the DACL's entries in that read's order. Nothing else
/// is changed.
///
/// Marks are only ever added, and only between descriptors that otherwise agree on owner, group
/// and DACL. Entries may differ in order as long as none that allows moves across one that
/// denies, which Microsoft documents for its conversion to automatic inheritance too. Anything
/// else is an error: the object was changed between the reads, or Windows read its DACL in a way
/// that does not fit the other one. The documentation also lets one entry stand for several, but
/// here that could not be told from an entry removed between the reads.
pub fn with_inheritance(full: &[u8], resolved: &[u8]) -> Result<Vec<u8>, &'static str> {
    let base = Descriptor::parse(full).ok_or(MALFORMED)?;
    let marked = Descriptor::parse(resolved).ok_or(MALFORMED)?;
    if (base.owner, base.group) != (marked.owner, marked.group) {
        return Err("two reads differ in owner or group");
    }
    let (old, new): (&[Ace], &[Ace]) = match (&base.dacl, &marked.dacl) {
        (Dacl::Absent, Dacl::Absent) | (Dacl::Null, Dacl::Null) => (&[], &[]),
        (Dacl::Entries(a), Dacl::Entries(b)) => (a, b),
        _ => return Err(DACL_DIFFERS),
    };
    let (a, b) = (sorted(old), sorted(new));
    if !a
        .iter()
        .map(|ace| ace.unmarked())
        .eq(b.iter().map(|ace| ace.unmarked()))
    {
        return Err(DACL_DIFFERS);
    }
    let lost = base.control & DACL_MARKS & !marked.control != 0
        || a.iter()
            .zip(&b)
            .any(|(a, b)| a.inherited() && !b.inherited());
    if lost {
        return Err("two reads differ in the DACL's inheritance");
    }

    let mut out = full.to_vec();
    let control = base.control | marked.control & DACL_MARKS;
    out[CONTROL_AT..CONTROL_AT + 2].copy_from_slice(&control.to_le_bytes());
    // The same entries, so together they fill the same bytes, whatever their order.
    if let Some(first) = old.first() {
        let entries: Vec<u8> = new.iter().flat_map(|ace| ace.bytes).copied().collect();
        out[first.at..first.at + entries.len()].copy_from_slice(&entries);
    }
    Ok(out)
}

/// Whether the DACL is protected, and for each of its entries whether it is inherited.
#[cfg(all(test, windows))]
pub fn dacl_marks(bytes: &[u8]) -> Option<(bool, Vec<bool>)> {
    let descriptor = Descriptor::parse(bytes)?;
    let Dacl::Entries(entries) = &descriptor.dacl else {
        return None;
    };
    Some((
        descriptor.control & SE_DACL_PROTECTED != 0,
        entries.iter().map(Ace::inherited).collect(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SE_SACL_AUTO_INHERITED: u16 = 0x0800;
    const SE_RM_CONTROL_VALID: u16 = 0x4000;
    const ALLOW: u8 = 0;
    const DENY: u8 = 1;
    /// Object and container inherit.
    const OICI: u8 = 0x03;
    const FULL: u32 = 0x001f_01ff;

    fn le16(value: usize) -> [u8; 2] {
        u16::try_from(value)
            .expect("test descriptors are small")
            .to_le_bytes()
    }

    fn well_known(sub_authority: u32) -> Vec<u8> {
        let mut sid = vec![1, 1, 0, 0, 0, 0, 0, 5];
        sid.extend(sub_authority.to_le_bytes());
        sid
    }

    fn ace(kind: u8, flags: u8, mask: u32, who: u32) -> Vec<u8> {
        let sid = well_known(who);
        let mut ace = vec![kind, flags];
        ace.extend(le16(8 + sid.len()));
        ace.extend(mask.to_le_bytes());
        ace.extend(sid);
        ace
    }

    fn acl(entries: &[Vec<u8>], slack: usize) -> Vec<u8> {
        let size = 8 + entries.iter().map(Vec::len).sum::<usize>() + slack;
        let mut acl = vec![2, 0];
        acl.extend(le16(size));
        acl.extend(le16(entries.len()));
        acl.extend([0, 0]);
        acl.extend(entries.concat());
        acl.resize(size, 0xee);
        acl
    }

    /// Owner SYSTEM and group 32. A part that is `None` gets offset 0. `rm` is the resource
    /// manager's byte.
    fn descriptor(control: u16, rm: u8, sacl: Option<&[u8]>, dacl: Option<&[u8]>) -> Vec<u8> {
        let mut out = vec![1, rm];
        out.extend((control | SE_SELF_RELATIVE).to_le_bytes());
        let mut body = Vec::<u8>::new();
        for part in [Some(&*well_known(18)), Some(&*well_known(32)), sacl, dacl] {
            let at = part.map_or(0, |_| 20 + body.len());
            out.extend(le16(at));
            out.extend([0, 0]);
            body.extend(part.unwrap_or_default());
        }
        out.extend(body);
        out
    }

    /// The narrow read: no SACL.
    fn resolved(control: u16, entries: &[Vec<u8>]) -> Vec<u8> {
        descriptor(control | SE_DACL_PRESENT, 0, None, Some(&acl(entries, 0)))
    }

    #[test]
    fn marks_are_added_and_nothing_else_changes() {
        let audit = acl(&[ace(2, 0x40, 1, 18)], 0);
        let other =
            SE_DACL_PRESENT | SE_SACL_PRESENT | SE_SACL_AUTO_INHERITED | SE_RM_CONTROL_VALID;
        // Slack after the last entry is no part of the comparison.
        let full = |marks: u16, flags: u8| {
            let dacl = acl(&[ace(DENY, flags, 2, 18), ace(ALLOW, flags, FULL, 32)], 4);
            descriptor(other | marks, 7, Some(&audit), Some(&dacl))
        };
        for (marks, flags) in [
            (SE_DACL_PROTECTED, OICI),
            (0, INHERITED_ACE),
            (SE_DACL_AUTO_INHERITED, OICI | INHERITED_ACE),
            (0, 0),
        ] {
            let narrow = resolved(
                marks,
                &[ace(DENY, flags, 2, 18), ace(ALLOW, flags, FULL, 32)],
            );
            let unmarked = full(0, flags & !INHERITED_ACE);
            assert_eq!(
                with_inheritance(&unmarked, &narrow),
                Ok(full(marks, flags)),
                "{marks:#x} {flags:#x}"
            );
            // Read right the first time.
            assert_eq!(
                with_inheritance(&full(marks, flags), &narrow),
                Ok(full(marks, flags))
            );
        }
    }

    /// Windows puts explicit entries first when it works out the marks.
    #[test]
    fn entries_get_the_order_they_were_marked_in() {
        const READ: u32 = 0x0012_00a9;
        let id = INHERITED_ACE;
        // Entries of different lengths, so none lands where another was.
        let long = |flags: u8| {
            let mut ace = ace(ALLOW, flags, FULL, 32);
            ace.extend([0; 4]);
            ace[2] += 4;
            ace
        };
        let full = |entries: &[Vec<u8>]| {
            let audit = acl(&[ace(2, 0x40, 1, 18)], 0);
            descriptor(
                SE_DACL_PRESENT | SE_SACL_PRESENT | SE_SACL_AUTO_INHERITED,
                0,
                Some(&audit),
                Some(&acl(entries, 4)),
            )
        };
        for (before, after) in [
            // The last two are for the same account.
            (
                vec![ace(ALLOW, 0, FULL, 18), long(0), ace(ALLOW, 0, READ, 32)],
                vec![ace(ALLOW, 0, READ, 32), ace(ALLOW, id, FULL, 18), long(id)],
            ),
            // Within the denying entries and within the allowing ones.
            (
                vec![
                    ace(DENY, 0, 1, 18),
                    ace(DENY, 0, 2, 32),
                    long(0),
                    ace(ALLOW, 0, READ, 32),
                ],
                vec![
                    ace(DENY, 0, 2, 32),
                    ace(DENY, 0, 1, 18),
                    ace(ALLOW, 0, READ, 32),
                    long(id),
                ],
            ),
            // One of two equal entries is inherited.
            (
                vec![ace(ALLOW, id, READ, 32), ace(ALLOW, 0, READ, 32)],
                vec![ace(ALLOW, 0, READ, 32), ace(ALLOW, id, READ, 32)],
            ),
        ] {
            assert_eq!(
                with_inheritance(&full(&before), &resolved(0, &after)),
                Ok(full(&after))
            );
        }
    }

    #[test]
    fn an_order_with_another_effect_is_refused() {
        const CALLBACK: u8 = 9;
        let (a, b) = (ace(ALLOW, 0, 1, 18), ace(ALLOW, 0, 2, 32));
        let deny = ace(DENY, 0, 2, 18);
        let (other, another) = (ace(CALLBACK, 0, 1, 18), ace(CALLBACK, 0, 2, 32));
        for (before, after) in [
            ([&deny, &a, &b], [&a, &deny, &b]),
            ([&a, &deny, &b], [&b, &deny, &a]),
            ([&a, &other, &b], [&b, &other, &a]),
            ([&a, &other, &another], [&a, &another, &other]),
        ] {
            let read = |entries: [&Vec<u8>; 3]| resolved(0, &entries.map(Clone::clone));
            assert_eq!(
                with_inheritance(&read(before), &read(after)),
                Err(DACL_DIFFERS)
            );
        }
    }

    /// An explicit entry can equal an inherited one. Losing it, or the mark of the other, is a
    /// change of the object and not of how it was read.
    #[test]
    fn equal_entries_are_counted() {
        let (explicit, inherited) = (ace(ALLOW, 0, 1, 32), ace(ALLOW, INHERITED_ACE, 1, 32));
        let both = resolved(0, &[explicit.clone(), inherited.clone()]);
        assert_eq!(
            with_inheritance(&both, &resolved(0, std::slice::from_ref(&inherited))),
            Err(DACL_DIFFERS)
        );
        assert!(with_inheritance(&both, &resolved(0, &[explicit.clone(), explicit])).is_err());
        let marked = resolved(0, &[inherited.clone(), inherited]);
        assert_eq!(with_inheritance(&both, &marked), Ok(marked));
    }

    #[test]
    fn a_dacl_that_differs_otherwise_is_refused() {
        let (deny, allow) = (ace(DENY, 0, 2, 18), ace(ALLOW, 0, FULL, 32));
        let full = resolved(0, &[deny.clone(), allow.clone()]);
        for entries in [
            vec![allow.clone(), deny.clone()],
            vec![deny.clone()],
            vec![deny.clone(), allow.clone(), allow.clone()],
            vec![deny.clone(), ace(ALLOW, 0, 1, 32)],
            vec![deny.clone(), ace(ALLOW, 0, FULL, 33)],
            vec![deny.clone(), ace(DENY, 0, FULL, 32)],
            vec![deny.clone(), ace(ALLOW, OICI, FULL, 32)],
        ] {
            assert!(with_inheritance(&full, &resolved(SE_DACL_PROTECTED, &entries)).is_err());
        }
        let mut owner = resolved(SE_DACL_PROTECTED, &[deny.clone(), allow.clone()]);
        owner[20 + 8] ^= 1;
        assert!(with_inheritance(&full, &owner).is_err());

        // A mark is never taken away.
        let plain = resolved(0, &[deny, allow]);
        for control in [SE_DACL_PROTECTED, SE_DACL_AUTO_INHERITED] {
            let marked = resolved(control, &[ace(DENY, 0, 2, 18), ace(ALLOW, 0, FULL, 32)]);
            assert!(with_inheritance(&marked, &plain).is_err());
        }
        let inherited = [ace(DENY, 0, 2, 18), ace(ALLOW, INHERITED_ACE, FULL, 32)];
        assert!(with_inheritance(&resolved(0, &inherited), &plain).is_err());
    }

    /// No DACL and one without a list allow everything, an empty one nothing.
    #[test]
    fn absent_null_and_empty_dacls_are_told_apart() {
        let kinds = [
            descriptor(0, 0, None, None),
            descriptor(SE_DACL_PRESENT, 0, None, None),
            resolved(0, &[]),
        ];
        for (i, full) in kinds.iter().enumerate() {
            for (j, narrow) in kinds.iter().enumerate() {
                let joined = with_inheritance(full, narrow);
                if i == j {
                    assert_eq!(joined.as_ref(), Ok(full));
                } else {
                    assert!(joined.is_err(), "{i} {j}");
                }
            }
        }
        let protected = resolved(SE_DACL_PROTECTED, &[]);
        assert_eq!(with_inheritance(&kinds[2], &protected), Ok(protected));
    }

    #[test]
    fn truncated_or_inconsistent_input_is_refused() {
        let entries = [ace(DENY, 0, 2, 18), ace(ALLOW, 0, FULL, 32)];
        let whole = resolved(0, &entries);
        for end in 0..whole.len() {
            assert_eq!(with_inheritance(&whole[..end], &whole), Err(MALFORMED));
            assert_eq!(with_inheritance(&whole, &whole[..end]), Err(MALFORMED));
        }
        let dacl = whole.len() - acl(&entries, 0).len();
        for (at, value) in [
            // Not self-relative.
            (3, 0),
            // The list ends inside its last entry, and has more entries than it holds.
            (dacl + 2, 40),
            (dacl + 4, 3),
            // An entry shorter than its own header.
            (dacl + 8 + 2, 3),
        ] {
            let mut bad = whole.clone();
            bad[at] = value;
            assert_eq!(with_inheritance(&bad, &whole), Err(MALFORMED), "{at}");
        }

        // An empty list has to be there whole too.
        let empty = resolved(0, &[]);
        assert!(with_inheritance(&empty, &empty).is_ok());
        for end in 0..empty.len() {
            assert_eq!(with_inheritance(&empty[..end], &empty), Err(MALFORMED));
        }
        for size in [7, 9] {
            let mut bad = empty.clone();
            bad[empty.len() - 6] = size;
            assert_eq!(with_inheritance(&bad, &empty), Err(MALFORMED), "{size}");
        }
    }

    /// A mark set in the DACL must not show up in another part.
    #[test]
    fn a_dacl_that_shares_its_bytes_is_refused() {
        let list = [ace(ALLOW, 0, FULL, 32)];
        let marked = resolved(0, &[ace(ALLOW, INHERITED_ACE, FULL, 32)]);
        let whole = descriptor(
            SE_DACL_PRESENT | SE_SACL_PRESENT,
            0,
            Some(&acl(&list, 0)),
            Some(&acl(&list, 0)),
        );
        assert!(with_inheritance(&whole, &marked).is_ok());
        let (sacl_at, dacl_at) = (12, 16);
        let mut shared = whole.clone();
        shared.copy_within(dacl_at..dacl_at + 4, sacl_at);
        assert_eq!(with_inheritance(&shared, &marked), Err(MALFORMED));
        // The owner's SID read from the entry's own.
        let mut shared = whole;
        shared[4] = shared[dacl_at] + 16;
        assert_eq!(with_inheritance(&shared, &marked), Err(MALFORMED));
    }
}
