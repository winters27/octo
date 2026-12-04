package model

// Octo's lyrics oracle hook: every input a lyrics parser receives is appended, as one JSON line, to
// the file OCTO_RECORD names. Not part of Navidrome; copied into a scratch checkout to run its tests.

import (
	"encoding/json"
	"os"
	"sync"
)

var octoRecordMu sync.Mutex

func octoRecord(lang string, contents []byte) {
	path := os.Getenv("OCTO_RECORD")
	if path == "" {
		return
	}
	octoRecordMu.Lock()
	defer octoRecordMu.Unlock()
	f, err := os.OpenFile(path, os.O_APPEND|os.O_CREATE|os.O_WRONLY, 0o644)
	if err != nil {
		panic(err)
	}
	defer f.Close()
	line, err := json.Marshal(struct {
		Lang string `json:"lang"`
		Text []byte `json:"text"`
	}{lang, contents})
	if err != nil {
		panic(err)
	}
	if _, err := f.Write(append(line, '\n')); err != nil {
		panic(err)
	}
}
