package main

import (
	"encoding/json"
	"testing"
)

// The lines the app writes for an edit and for a file (src/main.rs, send).
func TestCaptionOfEditAndFile(t *testing.T) {
	var c command
	for _, line := range []string{
		`{"cmd":"edit","chat":"1@s.whatsapp.net","message":"A","text":"new","caption":false}`,
		`{"cmd":"edit","chat":"1@s.whatsapp.net","message":"A","text":"new","caption":true}`,
	} {
		c = command{}
		if err := json.Unmarshal([]byte(line), &c); err != nil {
			t.Fatalf("%s: %v", line, err)
		}
		if c.Cmd != "edit" || c.Message != "A" || c.Text != "new" {
			t.Fatalf("read as %+v", c)
		}
	}
	c = command{}
	if err := json.Unmarshal([]byte(`{"cmd":"send_file","chat":"1","path":"/x","caption":"at the sea"}`), &c); err != nil {
		t.Fatal(err)
	}
	if s, _ := c.Caption.(string); s != "at the sea" {
		t.Fatalf("caption %v", c.Caption)
	}
}
