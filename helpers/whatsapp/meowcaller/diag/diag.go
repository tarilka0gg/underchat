// Package diag stands in for meowcaller's diagnostics recorder, which writes
// call keys and sound to files. This one writes nothing.
package diag

// Recorder records nothing.
type Recorder struct{}

// Emit does nothing.
func (*Recorder) Emit(string, map[string]any) {}
