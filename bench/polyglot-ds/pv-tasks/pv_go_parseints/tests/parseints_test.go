package parseints

import (
	"reflect"
	"testing"
)

func TestSum(t *testing.T) {
	if got := Sum(nil); got != 0 {
		t.Fatalf("Sum(nil) = %d, want 0", got)
	}
	if got := Sum([]int{}); got != 0 {
		t.Fatalf("Sum([]) = %d, want 0", got)
	}
	if got := Sum([]int{1, 2, 3}); got != 6 {
		t.Fatalf("Sum([1 2 3]) = %d, want 6", got)
	}
	if got := Sum([]int{-1, 5, -2}); got != 2 {
		t.Fatalf("Sum([-1 5 -2]) = %d, want 2", got)
	}
}

func TestParseInts(t *testing.T) {
	got, err := ParseInts("1, 2,3")
	if err != nil {
		t.Fatalf("unexpected error: %v", err)
	}
	if !reflect.DeepEqual(got, []int{1, 2, 3}) {
		t.Fatalf("ParseInts(\"1, 2,3\") = %v, want [1 2 3]", got)
	}

	got, err = ParseInts("")
	if err != nil || len(got) != 0 {
		t.Fatalf("ParseInts(\"\") = %v, %v; want empty, nil", got, err)
	}

	got, err = ParseInts("-1,2")
	if err != nil || !reflect.DeepEqual(got, []int{-1, 2}) {
		t.Fatalf("ParseInts(\"-1,2\") = %v, %v; want [-1 2], nil", got, err)
	}

	if _, err := ParseInts("1,x"); err == nil {
		t.Fatal("ParseInts(\"1,x\") should return an error")
	}
	if _, err := ParseInts("1.5"); err == nil {
		t.Fatal("ParseInts(\"1.5\") should return an error")
	}
}
