package textcas

type diffOpKind int

const (
	opEqual diffOpKind = iota
	opDelete
	opInsert
	opReplace
)

type diffOp struct {
	kind     diffOpKind
	oldStart int
	oldEnd   int
	newStart int
	newEnd   int
}

// diffSlicesPatience computes Patience diff (aligning unique common elements via LIS, then
// recursively diffing gaps with Myers), producing coalesced Equal/Delete/Insert/Replace ops.
func diffSlicesPatience(oldSlice, newSlice []string) []diffOp {
	raw := patienceRec(oldSlice, newSlice, 0, len(oldSlice), 0, len(newSlice))
	return coalesceOps(raw)
}

// diffSlicesMyers computes shortest-edit-script Myers diff, producing coalesced ops.
func diffSlicesMyers(oldSlice, newSlice []string) []diffOp {
	raw := myersRange(oldSlice, newSlice, 0, len(oldSlice), 0, len(newSlice))
	return coalesceOps(raw)
}

func patienceRec(oldSlice, newSlice []string, os, oe, ns, ne int) []diffOp {
	// Trim common prefix and suffix first.
	prefix := 0
	for os+prefix < oe && ns+prefix < ne && oldSlice[os+prefix] == newSlice[ns+prefix] {
		prefix++
	}
	var out []diffOp
	if prefix > 0 {
		out = append(out, diffOp{
			kind:     opEqual,
			oldStart: os,
			oldEnd:   os + prefix,
			newStart: ns,
			newEnd:   ns + prefix,
		})
		os += prefix
		ns += prefix
	}

	suffix := 0
	for oe-suffix > os && ne-suffix > ns && oldSlice[oe-1-suffix] == newSlice[ne-1-suffix] {
		suffix++
	}
	oeMid := oe - suffix
	neMid := ne - suffix

	if os < oeMid || ns < neMid {
		if os == oeMid {
			out = append(out, diffOp{kind: opInsert, oldStart: os, oldEnd: os, newStart: ns, newEnd: neMid})
		} else if ns == neMid {
			out = append(out, diffOp{kind: opDelete, oldStart: os, oldEnd: oeMid, newStart: ns, newEnd: ns})
		} else {
			anchors := patienceAnchors(oldSlice[os:oeMid], newSlice[ns:neMid])
			if len(anchors) == 0 {
				out = append(out, myersRange(oldSlice, newSlice, os, oeMid, ns, neMid)...)
			} else {
				curOld := os
				curNew := ns
				for _, a := range anchors {
					ao := os + a[0]
					an := ns + a[1]
					if curOld < ao || curNew < an {
						out = append(out, patienceRec(oldSlice, newSlice, curOld, ao, curNew, an)...)
					}
					out = append(out, diffOp{
						kind:     opEqual,
						oldStart: ao,
						oldEnd:   ao + 1,
						newStart: an,
						newEnd:   an + 1,
					})
					curOld = ao + 1
					curNew = an + 1
				}
				if curOld < oeMid || curNew < neMid {
					out = append(out, patienceRec(oldSlice, newSlice, curOld, oeMid, curNew, neMid)...)
				}
			}
		}
	}

	if suffix > 0 {
		out = append(out, diffOp{
			kind:     opEqual,
			oldStart: oeMid,
			oldEnd:   oe,
			newStart: neMid,
			newEnd:   ne,
		})
	}
	return out
}

func patienceAnchors(oldSlice, newSlice []string) [][2]int {
	type posCount struct {
		pos   int
		count int
	}
	oldMap := make(map[string]posCount, len(oldSlice))
	for i, s := range oldSlice {
		pc := oldMap[s]
		pc.count++
		pc.pos = i
		oldMap[s] = pc
	}
	newMap := make(map[string]posCount, len(newSlice))
	for j, s := range newSlice {
		pc := newMap[s]
		pc.count++
		pc.pos = j
		newMap[s] = pc
	}

	var pairs [][2]int
	for i, s := range oldSlice {
		if oldMap[s].count == 1 {
			if np, ok := newMap[s]; ok && np.count == 1 {
				pairs = append(pairs, [2]int{i, np.pos})
			}
		}
	}
	if len(pairs) == 0 {
		return nil
	}

	// Longest increasing subsequence on pairs[*][1].
	n := len(pairs)
	tails := make([]int, 0, n)
	prev := make([]int, n)
	for i := 0; i < n; i++ {
		prev[i] = -1
		y := pairs[i][1]
		lo, hi := 0, len(tails)
		for lo < hi {
			mid := (lo + hi) / 2
			if pairs[tails[mid]][1] < y {
				lo = mid + 1
			} else {
				hi = mid
			}
		}
		if lo > 0 {
			prev[i] = tails[lo-1]
		}
		if lo == len(tails) {
			tails = append(tails, i)
		} else {
			tails[lo] = i
		}
	}

	lis := make([][2]int, len(tails))
	idx := tails[len(tails)-1]
	for k := len(tails) - 1; k >= 0; k-- {
		lis[k] = pairs[idx]
		idx = prev[idx]
	}
	return lis
}

func myersRange(oldSlice, newSlice []string, os, oe, ns, ne int) []diffOp {
	a := oldSlice[os:oe]
	b := newSlice[ns:ne]
	n := len(a)
	m := len(b)
	if n == 0 && m == 0 {
		return nil
	}
	if n == 0 {
		return []diffOp{{kind: opInsert, oldStart: os, oldEnd: os, newStart: ns, newEnd: ne}}
	}
	if m == 0 {
		return []diffOp{{kind: opDelete, oldStart: os, oldEnd: oe, newStart: ns, newEnd: ns}}
	}

	maxD := n + m
	// Row d stores only the d+1 reachable diagonals, indexed by (k+d)/2.
	// Retain rows for backtracking, including the same tie break in both passes.
	var trace [][]int
	var prev []int

	foundD := -1
	for d := 0; d <= maxD; d++ {
		row := make([]int, d+1)
		for i := range row {
			k := 2*i - d
			var x int
			if d > 0 {
				if i == 0 || (i < d && prev[i-1] < prev[i]) {
					x = prev[i]
				} else {
					x = prev[i-1] + 1
				}
			}
			y := x - k
			for x < n && y < m && a[x] == b[y] {
				x++
				y++
			}
			row[i] = x
			if x >= n && y >= m {
				foundD = d
				break
			}
		}
		if foundD >= 0 {
			break
		}
		trace = append(trace, row)
		prev = row
	}

	// Backtrack edits.
	type step struct {
		kind diffOpKind
		ox   int
		ny   int
	}
	var rev []step
	x, y := n, m
	for d := foundD; d > 0; d-- {
		prevV := trace[d-1]
		k := x - y
		i := (k + d) / 2
		prevK := k + 1
		if i > 0 && (i == d || prevV[i-1] >= prevV[i]) {
			prevK = k - 1
			i--
		}
		prevX := prevV[i]
		prevY := prevX - prevK
		for x > prevX && y > prevY {
			x--
			y--
			rev = append(rev, step{kind: opEqual, ox: x, ny: y})
		}
		if x == prevX {
			y--
			rev = append(rev, step{kind: opInsert, ox: x, ny: y})
		} else {
			x--
			rev = append(rev, step{kind: opDelete, ox: x, ny: y})
		}
	}
	for x > 0 && y > 0 {
		x--
		y--
		rev = append(rev, step{kind: opEqual, ox: x, ny: y})
	}

	// Reverse and convert to ops.
	ops := make([]diffOp, 0, len(rev))
	for i := len(rev) - 1; i >= 0; i-- {
		s := rev[i]
		switch s.kind {
		case opEqual:
			ops = append(ops, diffOp{
				kind:     opEqual,
				oldStart: os + s.ox,
				oldEnd:   os + s.ox + 1,
				newStart: ns + s.ny,
				newEnd:   ns + s.ny + 1,
			})
		case opDelete:
			ops = append(ops, diffOp{
				kind:     opDelete,
				oldStart: os + s.ox,
				oldEnd:   os + s.ox + 1,
				newStart: ns + s.ny,
				newEnd:   ns + s.ny,
			})
		case opInsert:
			ops = append(ops, diffOp{
				kind:     opInsert,
				oldStart: os + s.ox,
				oldEnd:   os + s.ox,
				newStart: ns + s.ny,
				newEnd:   ns + s.ny + 1,
			})
		}
	}
	return ops
}

// coalesceOps merges adjacent equal runs and combines adjacent delete/insert runs into Replace.
func coalesceOps(raw []diffOp) []diffOp {
	if len(raw) == 0 {
		return nil
	}
	var out []diffOp
	i := 0
	for i < len(raw) {
		if raw[i].kind == opEqual {
			op := raw[i]
			i++
			for i < len(raw) && raw[i].kind == opEqual {
				op.oldEnd = raw[i].oldEnd
				op.newEnd = raw[i].newEnd
				i++
			}
			if op.oldEnd > op.oldStart {
				out = append(out, op)
			}
			continue
		}
		// Accumulate contiguous non-equal run.
		oldStart := raw[i].oldStart
		oldEnd := raw[i].oldEnd
		newStart := raw[i].newStart
		newEnd := raw[i].newEnd
		i++
		for i < len(raw) && raw[i].kind != opEqual {
			if raw[i].oldEnd > oldEnd {
				oldEnd = raw[i].oldEnd
			}
			if raw[i].newEnd > newEnd {
				newEnd = raw[i].newEnd
			}
			i++
		}
		oldLen := oldEnd - oldStart
		newLen := newEnd - newStart
		switch {
		case oldLen > 0 && newLen > 0:
			out = append(out, diffOp{kind: opReplace, oldStart: oldStart, oldEnd: oldEnd, newStart: newStart, newEnd: newEnd})
		case oldLen > 0:
			out = append(out, diffOp{kind: opDelete, oldStart: oldStart, oldEnd: oldEnd, newStart: newStart, newEnd: newEnd})
		case newLen > 0:
			out = append(out, diffOp{kind: opInsert, oldStart: oldStart, oldEnd: oldEnd, newStart: newStart, newEnd: newEnd})
		}
	}
	return out
}

// groupOps splits ops into context-bounded groups matching difflib / similar::grouped_ops.
func groupOps(ops []diffOp, radius int) [][]diffOp {
	if len(ops) == 0 {
		return nil
	}
	hasChange := false
	for _, op := range ops {
		if op.kind != opEqual {
			hasChange = true
			break
		}
	}
	if !hasChange {
		return nil
	}

	copied := make([]diffOp, len(ops))
	copy(copied, ops)

	if copied[0].kind == opEqual {
		if copied[0].oldEnd-copied[0].oldStart > radius {
			copied[0].oldStart = copied[0].oldEnd - radius
			copied[0].newStart = copied[0].newEnd - radius
		}
	}
	last := len(copied) - 1
	if copied[last].kind == opEqual {
		if copied[last].oldEnd-copied[last].oldStart > radius {
			copied[last].oldEnd = copied[last].oldStart + radius
			copied[last].newEnd = copied[last].newStart + radius
		}
	}

	var groups [][]diffOp
	var current []diffOp
	for _, op := range copied {
		if op.kind == opEqual {
			length := op.oldEnd - op.oldStart
			if length == 0 {
				continue
			}
			if length > radius*2 {
				if radius > 0 {
					current = append(current, diffOp{
						kind:     opEqual,
						oldStart: op.oldStart,
						oldEnd:   op.oldStart + radius,
						newStart: op.newStart,
						newEnd:   op.newStart + radius,
					})
				}
				if len(current) > 0 {
					groups = append(groups, current)
				}
				current = nil
				if radius > 0 {
					current = append(current, diffOp{
						kind:     opEqual,
						oldStart: op.oldEnd - radius,
						oldEnd:   op.oldEnd,
						newStart: op.newEnd - radius,
						newEnd:   op.newEnd,
					})
				}
				continue
			}
		}
		current = append(current, op)
	}
	if len(current) > 0 {
		groups = append(groups, current)
	}
	return groups
}
