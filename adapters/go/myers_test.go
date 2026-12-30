package textcas

import (
	"reflect"
	"testing"
)

func TestMyersTraceBoundaries(t *testing.T) {
	for _, tc := range []struct {
		a, b []string
		want []diffOp
	}{
		{[]string{"a"}, []string{"a"}, []diffOp{{opEqual, 1, 2, 2, 3}}},
		{[]string{"a", "b", "a"}, []string{"b", "a", "b"}, []diffOp{{opDelete, 1, 2, 2, 2}, {opEqual, 2, 4, 2, 4}, {opInsert, 4, 4, 4, 5}}},
		{[]string{"末"}, []string{"首", "中", "末"}, []diffOp{{opInsert, 1, 1, 2, 4}, {opEqual, 1, 2, 4, 5}}},
		{[]string{"首", "中", "末"}, []string{"末"}, []diffOp{{opDelete, 1, 3, 2, 2}, {opEqual, 3, 4, 2, 3}}},
	} {
		a, b := append([]string{"prefix"}, tc.a...), append([]string{"p", "q"}, tc.b...)
		got := coalesceOps(myersRange(a, b, 1, len(a), 2, len(b)))
		if !reflect.DeepEqual(got, tc.want) {
			t.Errorf("%v -> %v: got %v, want %v", tc.a, tc.b, got, tc.want)
		}
	}
}
