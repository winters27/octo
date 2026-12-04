package model

// Octo's lyrics oracle: Navidrome v0.65.0's own lyrics code (and the Go libraries under it) run
// over a corpus, written as the goldens and tables Octo's Rust port is tested against. Not part of
// Navidrome; copied into a scratch checkout's model package to run. See Octo's
// crates/octo-library/testdata/lyrics/NOTICE.md for the command.

import (
	"bufio"
	"bytes"
	"cmp"
	"context"
	"encoding/json"
	"encoding/xml"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"math"
	"math/rand/v2"
	"net/url"
	"os"
	"path/filepath"
	"runtime"
	"slices"
	"sort"
	"strconv"
	"strings"
	"testing"
	"unicode"
	"unicode/utf8"

	"github.com/navidrome/navidrome/utils/str"
	"gopkg.in/yaml.v3"
)

type octoInput struct {
	Lang string
	Text string
}

// octoSeen keeps the first of each input, in order.
type octoSeen struct {
	keys map[string]bool
	list []octoInput
}

func (s *octoSeen) add(lang, text string) {
	if !utf8.ValidString(text) || !utf8.ValidString(lang) {
		return
	}
	key := lang + "\x00" + text
	if s.keys == nil {
		s.keys = map[string]bool{}
	}
	if s.keys[key] {
		return
	}
	s.keys[key] = true
	s.list = append(s.list, octoInput{lang, text})
}

func octoTexts(list []octoInput) []string {
	var seen octoSeen
	for _, in := range list {
		seen.add("", in.Text)
	}
	out := make([]string, 0, len(seen.list))
	for _, in := range seen.list {
		out = append(out, in.Text)
	}
	return out
}

func octoRecorded(t *testing.T, path string) []octoInput {
	f, err := os.Open(path)
	if err != nil {
		t.Fatal(err)
	}
	defer f.Close()
	var out []octoInput
	sc := bufio.NewScanner(f)
	sc.Buffer(make([]byte, 1<<20), 1<<28)
	for sc.Scan() {
		var rec struct {
			Lang string `json:"lang"`
			Text []byte `json:"text"`
		}
		if err := json.Unmarshal(sc.Bytes(), &rec); err != nil {
			t.Fatal(err)
		}
		out = append(out, octoInput{rec.Lang, string(rec.Text)})
	}
	if err := sc.Err(); err != nil {
		t.Fatal(err)
	}
	// Ginkgo shuffles its top-level containers on every run, so the recorded order is not
	// stable; sorted, the corpus (and every mutation drawn from it) is the same on each run.
	slices.SortFunc(out, func(a, b octoInput) int {
		return cmp.Or(strings.Compare(a.Lang, b.Lang), strings.Compare(a.Text, b.Text))
	})
	return out
}

func octoConcat(e ast.Expr) (string, bool) {
	switch e := e.(type) {
	case *ast.BasicLit:
		if e.Kind != token.STRING {
			return "", false
		}
		s, err := strconv.Unquote(e.Value)
		return s, err == nil
	case *ast.BinaryExpr:
		if e.Op != token.ADD {
			return "", false
		}
		a, ok := octoConcat(e.X)
		if !ok {
			return "", false
		}
		b, ok := octoConcat(e.Y)
		return a + b, ok
	case *ast.ParenExpr:
		return octoConcat(e.X)
	}
	return "", false
}

// octoLiterals collects every string literal (and constant concatenation) in the files the
// patterns match, in file order.
func octoLiterals(t *testing.T, patterns ...string) []string {
	var out []string
	fset := token.NewFileSet()
	for _, pattern := range patterns {
		files, err := filepath.Glob(pattern)
		if err != nil || len(files) == 0 {
			t.Fatalf("no files for %s", pattern)
		}
		sort.Strings(files)
		for _, file := range files {
			f, err := parser.ParseFile(fset, file, nil, 0)
			if err != nil {
				t.Fatal(err)
			}
			ast.Inspect(f, func(n ast.Node) bool {
				if e, ok := n.(ast.Expr); ok {
					if s, ok := octoConcat(e); ok {
						out = append(out, s)
						if _, bin := e.(*ast.BinaryExpr); bin {
							return false
						}
					}
				}
				return true
			})
		}
	}
	return out
}

var octoDict = []string{
	"<", ">", "&", "&amp;", "&lt;", "&#38;", "&#x26;", "&#0;", "&#x110000;", "&nbsp;", "&bogus;",
	"&notit;", ";", "\"", "'", "=", "/", "</", "/>", "<br/>", "<p>", "</p>", "<span>", "</span>",
	"<b>", "<script>", "</script>", "<style>", "<title>", "<textarea>", "<!--", "-->", "<!DOCTYPE x>",
	"<![CDATA[", "]]>", "<?xml version=\"1.0\"?>", "<?pi x?>", "\n", "\r\n", "\r", "\t", "\v", "\f",
	" ", " ", "\u0085", "　", " ", "\ufeff", "\x00", "\x7f", "İ", "ı", "K", "ſ",
	"ß", "é", "😀", "[", "]", ":", ".", ",", "-", "--", "-->", "[00:01.00]", "[1:02:03.456]",
	"[00:02]", "[ar:x]", "[ti:y]", "[offset:500]", "[offset:-x]", "[lang:fra]", "[al:z]",
	"[bg:<00:01.00>oh <00:01.50>ah]", "<00:01.50>", "<1:00.5>", "00:00:01,000 --> 00:00:02,000",
	"1\n", "\n\n", "version: 1.0\n", "version: \"1.0\"\n", "metadata:\n  language: de\n",
	"lines:\n", "  - text: a\n    start_ms: 10\n", "    words:\n      - text: w\n        start_ms: 5\n",
	"start_ms: ", "end_ms: ", "null", "~", "*a", "&a ", "!!str ", "!!int ", "!!float ", "<<: ",
	"{", "}", "- ", "? ", "#", "%YAML 1.1\n", "---\n", "...\n", "|\n", ">-\n", "  ", "0x1F", "0o17",
	"0b101", "1_000", ".inf", "yes", "on", "True", "begin=\"1.5s\"", "end=\"00:00:02.000\"",
	"dur=\"10f\"", "begin=\"0.170\"", "begin=\"1:02:03:04.5\"", "xml:lang=\"en\"", "ttm:agent=\"v1\"",
	"role=\"x-bg\"", "<tt xmlns=\"http://www.w3.org/ns/ttml\">", "</tt>", "<body>", "<div>",
	"<p begin=\"1s\" end=\"2s\">", "inf", "NaN", "1e400", "0x1p-2", "9999999999999999999", "-1",
	"+5", "_",
}

// octoMutate applies one to three edits at character boundaries.
func octoMutate(rng *rand.Rand, seed string) string {
	r := []rune(seed)
	ops := 1 + rng.IntN(3)
	for i := 0; i < ops; i++ {
		at := rng.IntN(len(r) + 1)
		switch rng.IntN(6) {
		case 0, 1:
			ins := []rune(octoDict[rng.IntN(len(octoDict))])
			r = append(r[:at:at], append(ins, r[at:]...)...)
		case 2:
			end := min(at+1+rng.IntN(8), len(r))
			r = append(r[:at:at], r[end:]...)
		case 3:
			end := min(at+1+rng.IntN(16), len(r))
			span := append([]rune(nil), r[at:end]...)
			r = append(r[:end:end], append(span, r[end:]...)...)
		case 4:
			if at < len(r) {
				ins := []rune(octoDict[rng.IntN(len(octoDict))])
				r = append(r[:at:at], append(ins, r[at+1:]...)...)
			}
		case 5:
			if rng.IntN(4) == 0 {
				r = r[:at]
			}
		}
	}
	return string(r)
}

func octoMutants(rng *rand.Rand, seeds []string, perSeed, maxLen int) []string {
	var out []string
	for _, seed := range seeds {
		if len(seed) > maxLen {
			continue
		}
		for i := 0; i < perSeed; i++ {
			out = append(out, octoMutate(rng, seed))
		}
	}
	return out
}

// octoWrite writes one JSON value per line inside a JSON array.
// octoTrunc is Go's int64(f) at run time (on amd64: truncation, and the minimum int64 for NaN
// and anything out of range).
//
//go:noinline
func octoTrunc(f float64) int64 {
	return int64(f)
}

// octoStrconvCases runs strconv's own test literals, edge cases and mutations of both through
// ParseInt and ParseUint in every base the ports call, and ParseFloat with int64 truncation.
// Floats are written as their bits in hex, so the comparison is exact.
func octoStrconvCases(t *testing.T, rng *rand.Rand, goroot string) []any {
	var set octoSeen
	for _, s := range octoLiterals(t,
		filepath.Join(goroot, "src/internal/strconv/atoi_test.go"),
		filepath.Join(goroot, "src/internal/strconv/atof_test.go"),
	) {
		if len(s) <= 64 {
			set.add("", s)
		}
	}
	for _, s := range []string{
		"", "0", "-0", "+0", "1_000", "0x_1", "0b101", "0o17", "017", "0X1P-2", "0x1.8p1",
		"1e309", "-1e309", "1e-400", "inf", "-Inf", "+INFINITY", "nan", "NaN", ".5", "5.", ".",
		"9223372036854775807", "9223372036854775808", "-9223372036854775808",
		"-9223372036854775809", "18446744073709551615", "18446744073709551616", "1.5", "-1.5",
		"2.5", "9.3e18", "-9.3e18", "9.2233720368547758e18", " 1", "1 ", "_1", "1__0", "0x",
		"0b", "0o", "1_", "0_1", "0x1p", "1e", "1e+", "0.170", "12", "07", "08", "0xFF", "-0b1",
	} {
		set.add("", s)
	}
	for _, m := range octoMutants(rng, octoTexts(set.list), 1, 64) {
		set.add("", m)
	}
	var cases []any
	for _, in := range set.list {
		c := map[string]any{"in": in.Text}
		for _, base := range []int{0, 2, 8, 10, 16} {
			c[fmt.Sprintf("int%d", base)] = nil
			if v, err := strconv.ParseInt(in.Text, base, 64); err == nil {
				c[fmt.Sprintf("int%d", base)] = strconv.FormatInt(v, 10)
			}
			c[fmt.Sprintf("uint%d", base)] = nil
			if v, err := strconv.ParseUint(in.Text, base, 64); err == nil {
				c[fmt.Sprintf("uint%d", base)] = strconv.FormatUint(v, 10)
			}
		}
		c["float"] = nil
		c["trunc"] = nil
		if f, err := strconv.ParseFloat(in.Text, 64); err == nil {
			c["float"] = strconv.FormatUint(math.Float64bits(f), 16)
			c["trunc"] = strconv.FormatInt(octoTrunc(f), 10)
		}
		cases = append(cases, c)
	}
	return cases
}

// octoSortCases records the order slices.SortFunc (Go's unstable pdqsort) leaves items with
// equal keys in, over sizes on both sides of its insertion-sort cutoff and key patterns that
// reach its partitioning, pattern breaking and heap sort fallbacks.
func octoSortCases(rng *rand.Rand) []any {
	type item struct{ key, index int }
	sizes := make([]int, 0, 50)
	for n := 0; n <= 40; n++ {
		sizes = append(sizes, n)
	}
	sizes = append(sizes, 50, 64, 100, 129, 200, 500, 1000)
	var cases []any
	for _, n := range sizes {
		for pattern := 0; pattern < 6; pattern++ {
			keys := make([]int, n)
			for i := range keys {
				switch pattern {
				case 0:
					keys[i] = rng.IntN(2)
				case 1:
					keys[i] = rng.IntN(5)
				case 2:
					keys[i] = rng.IntN(n + 1)
				case 3:
					keys[i] = i / 3
				case 4:
					keys[i] = (n - i) / 2
				case 5:
					keys[i] = i % 7
				}
			}
			items := make([]item, n)
			for i, k := range keys {
				items[i] = item{k, i}
			}
			slices.SortFunc(items, func(a, b item) int { return cmp.Compare(a.key, b.key) })
			order := make([]int, n)
			for i, it := range items {
				order[i] = it.index
			}
			cases = append(cases, map[string]any{"keys": keys, "order": order})
		}
	}
	return cases
}

func octoWrite(t *testing.T, path string, cases []any) {
	var buf bytes.Buffer
	buf.WriteString("[\n")
	for i, c := range cases {
		var line bytes.Buffer
		enc := json.NewEncoder(&line)
		enc.SetEscapeHTML(false)
		if err := enc.Encode(c); err != nil {
			t.Fatal(err)
		}
		buf.Write(bytes.TrimRight(line.Bytes(), "\n"))
		if i+1 < len(cases) {
			buf.WriteByte(',')
		}
		buf.WriteByte('\n')
	}
	buf.WriteString("]\n")
	if err := os.WriteFile(path, buf.Bytes(), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Logf("%s: %d cases, %d bytes", filepath.Base(path), len(cases), buf.Len())
}

// Authored inputs for the Go behaviors Navidrome's own tests do not reach.
var octoExtras = []string{
	"[00:01.00]Tom & Jerry <3\n[00:02.00]<i>whisper</i> <intro> &amp;lt; &lt;b&gt;\n[00:03.00]<script>alert(1)</script>after",
	"[00:01.00]<a href=\"http://example.com/a b?x=1&y=<2>#f\" onclick=\"x\">link</a>\n[00:02.00]<img src=\"javascript:alert(1)\"><img src=\"/rel/img.png\" alt=\"A b\">",
	"[00:01.00]line one\r\n[00:02.00]line two\r[00:03.00]line three\r\n",
	"[ar:Artist & Co]\n[ti:<b>Title</b>]\n[lang:ENG]\n[offset:+500]\n[00:01.00]a\n[offset:abc]\n[00:02.00]b",
	"[ar:Kelvin]\n[00:01.00]x\n[00:00.50][00:03.25]repeat <00:00.50>re<00:01.00>peat<00:01.20>\n[bg:<00:00.60>oh <00:00.90>ah]",
	"[1:02:03.456]hours\n[99:59.999]big\n[00:00.1]one digit\n[00:00.12]two\n[00:00.123]three",
	"plain line one\n\n\nplain line two\n   \n indent　\n",
	"Text before\n[00:01.00]then synced\ntrailing [00:02.00] mid-line\n[00:03.00]",
	"1\n00:00:01,000 --> 00:00:02,500\nFirst <b>line</b>\nsecond line\n\n2\r\n00:00:03.5 --> 00:00:04.75\r\nThird &amp; more\r\n\r\n3\n00:00:05,000 --> 00:00:06,000\n\n",
	"00:00:01,000 --> 00:00:02,000\nno index\n\n99\n00:00:03,000 --> bad\nskipped",
	"<tt xmlns=\"http://www.w3.org/ns/ttml\"><body><div><p begin=\"inf\" end=\"1e400\">a</p><p begin=\"0x1p3\" dur=\"nan\">b</p><p begin=\"+5\" end=\"-1\">c</p><p begin=\"1_0\">d</p></div></body></tt>",
	"<?xml version=\"1.0\" encoding=\"UTF-16\"?><tt xmlns=\"http://www.w3.org/ns/ttml\"><body><p begin=\"00:00:01.000\" end=\"00:00:02.000\">utf16 declared</p></body></tt>",
	"<?xml version=\"1.0\"?><tt><body><p begin=\"1s\">x&nbsp;y</p></body></tt>",
	"<tt><body><p begin=\"99999999999999999999:00:00\" end=\"1:00:00:00\">big</p><p begin=\"1:2:3:4.5\" end=\"1:2:3:10\">frames</p><p begin=\"10t\" end=\"20f\">ticks</p></body></tt>",
	"<tt ttp:frameRate=\"25\" ttp:frameRateMultiplier=\"1000 1001\" ttp:tickRate=\"10\" ttp:subFrameRate=\"2\"><body><p begin=\"00:00:01:12.1\" end=\"30t\">rates</p></body></tt>",
	"<tt><head><metadata><ttm:agent xml:id=\"v1\" type=\"person\"><ttm:name>Singer &amp; Co</ttm:name></ttm:agent><ttm:agent xml:id=\"g\" type=\"group\"/></metadata></head><body><p begin=\"1s\" end=\"3s\" ttm:agent=\"v1\"><span begin=\"1s\" end=\"2s\">Hel</span><span begin=\"2s\" end=\"3s\">lo</span><span ttm:role=\"x-bg\"><span begin=\"2.5s\" end=\"2.9s\">(oh)</span></span></p></body></tt>",
	"<TT><Body><P BEGIN=\"1S\" End=\"2s\">upper case</p></BODY></tt>",
	"<tt><body><p begin=\"1s\" end=\"2s\" itunes:key=\"L1\">main</p><p begin=\"3s\" itunes:key=\"L2\">second</p></body><iTunesMetadata><translations><translation xml:lang=\"FR\"><text for=\"L2\">deux</text><text for=\"L1\">un</text><text for=\"L9\">none</text></translation></translations><transliterations><transliteration xml:lang=\"ja-Latn\"><text for=\"L1\"><span begin=\"1s\" end=\"1.5s\">ma</span><span begin=\"1.5s\">in</span></text></transliteration></transliterations></iTunesMetadata></tt>",
	"version: 1.0\nmetadata:\n  title: T & <b>x</b>\n  artist: A\n  language: DE\n  offset_ms: -250\nlines:\n  - text: one\n    start_ms: 1000\n    words:\n      - text: \"on\"\n        start_ms: 1000\n      - text: e\n        start_ms: 1200\n        end_ms: 1400\n  - text: two\n    start_ms: 1300\n    end_ms: 2000\n  - text: three\n    start_ms: 2500\n",
	"version: \"1.0\"\nmetadata: {instrumental: yes}\n",
	"version: 1.00\nplain: |\n  a\n  b\n",
	"version: 1.0\nlines:\n  - &l {text: x, start_ms: 0x10}\n  - *l\n  - <<: *l\n    start_ms: 1.9\n",
	"version: 1.0\nversion: 1.0\nplain: dup\n",
	"version: 1.0\nlines:\n  - text: a\n    start_ms: 5\n    end_ms: null\n    words: []\n  - text: b\n    start_ms: notanumber\n",
	"version: !!str 1.0\nmetadata:\n  instrumental: on\n  duration_ms: 1_000\nplain: \"x\\ty\"\n",
	"version: 1.0\nmetadata:\n  title: !!binary 8J+Y\n  language: !!binary 2A==\nlines:\n  - text: a\n    start_ms: 1\n    words:\n      - text: !!binary /w==\n        start_ms: 1\n      - text: !!binary wq0=\n        start_ms: 2\n",
	"version: 1.0\nplain: !!binary 4oCo/yBhCgpiIA==\n",
	"\ufeff[00:01.00]bom\n",
	"\ufeff\ufeff[00:01.00]two boms\n",
	"[00:01.00]json     \x01 \x1f \x7f < > & \" \\ \x08 \x0c done",
	"   \n\t\n",
	"",
}

func octoParseCase(lang, text string) (out map[string]any) {
	defer func() {
		if r := recover(); r != nil {
			msg := fmt.Sprint(r)
			if !strings.Contains(msg, "hash of unhashable type") {
				out = map[string]any{"lang": lang, "text": text, "panic": msg}
				return
			}
			// yaml.v3 panics on a merge with a collection key, which only the Lyricsfile
			// probe (the last structured one) reaches. Octo treats that document as not a
			// Lyricsfile, so the expected result is the LRC/plain floor ParseLyrics falls to.
			list, err := plainLRC(lang, stripBOM([]byte(text)))
			encoded, jerr := json.Marshal(list)
			if jerr != nil {
				panic(jerr)
			}
			out = map[string]any{"lang": lang, "text": text, "err": err != nil, "json": string(encoded), "navidromePanics": true}
		}
	}()
	list, err := ParseLyrics(context.Background(), "", lang, []byte(text))
	encoded, jerr := json.Marshal(list)
	if jerr != nil {
		panic(jerr)
	}
	return map[string]any{"lang": lang, "text": text, "err": err != nil, "json": string(encoded)}
}

func octoXMLTokens(in string) []any {
	d := xml.NewDecoder(strings.NewReader(in))
	var toks []any
	for i := 0; i < 20000; i++ {
		tok, err := d.Token()
		if err != nil {
			if err.Error() == "EOF" {
				return append(toks, []any{"eof"})
			}
			return append(toks, []any{"error"})
		}
		switch t := tok.(type) {
		case xml.StartElement:
			attrs := []any{}
			for _, a := range t.Attr {
				attrs = append(attrs, []any{a.Name.Space, a.Name.Local, a.Value})
			}
			toks = append(toks, []any{"start", t.Name.Space, t.Name.Local, attrs})
		case xml.EndElement:
			toks = append(toks, []any{"end", t.Name.Space, t.Name.Local})
		case xml.CharData:
			toks = append(toks, []any{"text", string(t)})
		case xml.Comment:
			toks = append(toks, []any{"comment", string(t)})
		case xml.ProcInst:
			toks = append(toks, []any{"procinst", t.Target, string(t.Inst)})
		case xml.Directive:
			toks = append(toks, []any{"directive", string(t)})
		}
	}
	return append(toks, []any{"cap"})
}

type octoYAMLWord struct {
	Text    string `json:"text"`
	StartMs int64  `json:"start_ms"`
	EndMs   *int64 `json:"end_ms"`
}

type octoYAMLLine struct {
	Text    string         `json:"text"`
	StartMs int64          `json:"start_ms"`
	EndMs   *int64         `json:"end_ms"`
	Words   []octoYAMLWord `json:"words"`
}

type octoYAMLMetadata struct {
	Title        string `json:"title"`
	Artist       string `json:"artist"`
	Album        string `json:"album"`
	DurationMs   int64  `json:"duration_ms"`
	OffsetMs     int64  `json:"offset_ms"`
	Language     string `json:"language"`
	Instrumental bool   `json:"instrumental"`
}

type octoYAMLDoc struct {
	Version  string           `json:"version"`
	Metadata octoYAMLMetadata `json:"metadata"`
	Lines    []octoYAMLLine   `json:"lines"`
	Plain    string           `json:"plain"`
}

func octoYAMLCase(in string) (out map[string]any) {
	defer func() {
		if r := recover(); r != nil {
			// yaml.v3 panics on a merge whose key is a mapping or sequence; Octo reads that as
			// a failed decode.
			if strings.Contains(fmt.Sprint(r), "hash of unhashable type") {
				out = map[string]any{"in": in, "err": true, "doc": nil}
				return
			}
			out = map[string]any{"in": in, "panic": fmt.Sprint(r)}
		}
	}()
	var doc lyricsfileDocument
	dec := yaml.NewDecoder(bytes.NewReader([]byte(in)))
	dec.KnownFields(false)
	if err := dec.Decode(&doc); err != nil {
		return map[string]any{"in": in, "err": true, "doc": nil}
	}
	mirror := octoYAMLDoc{
		Version: doc.Version,
		Metadata: octoYAMLMetadata{
			Title: doc.Metadata.Title, Artist: doc.Metadata.Artist, Album: doc.Metadata.Album,
			DurationMs: doc.Metadata.DurationMs, OffsetMs: doc.Metadata.OffsetMs,
			Language: doc.Metadata.Language, Instrumental: doc.Metadata.Instrumental,
		},
		Lines: []octoYAMLLine{},
		Plain: doc.Plain,
	}
	for _, l := range doc.Lines {
		line := octoYAMLLine{Text: l.Text, StartMs: l.StartMs, EndMs: l.EndMs, Words: []octoYAMLWord{}}
		for _, w := range l.Words {
			line.Words = append(line.Words, octoYAMLWord{Text: w.Text, StartMs: w.StartMs, EndMs: w.EndMs})
		}
		mirror.Lines = append(mirror.Lines, line)
	}
	encoded, err := json.Marshal(mirror)
	if err != nil {
		panic(err)
	}
	return map[string]any{"in": in, "err": false, "doc": string(encoded)}
}

func octoSanitizeCase(in string) (out map[string]any) {
	defer func() {
		if r := recover(); r != nil {
			out = map[string]any{"in": in, "panic": fmt.Sprint(r)}
		}
	}()
	return map[string]any{"in": in, "out": str.SanitizeText(in)}
}

func octoRustChar(r rune) string {
	return fmt.Sprintf("'\\u{%x}'", r)
}

func octoTables(t *testing.T, path string) {
	var b strings.Builder
	b.WriteString("//! Go 1.27's Unicode tables the lyrics parsers depend on, written by the lyrics oracle\n")
	b.WriteString("//! (`tools/octo_lyrics_oracle_test.go`); never edited by hand.\n\n")
	b.WriteString("/// Go's `unicode.SimpleFold` for every character it moves, ordered by character.\n")
	b.WriteString("#[rustfmt::skip]\npub(super) static SIMPLE_FOLD: &[(char, char)] = &[\n")
	folds := 0
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			continue
		}
		if f := unicode.SimpleFold(r); f != r {
			fmt.Fprintf(&b, "    (%s, %s),\n", octoRustChar(r), octoRustChar(f))
			folds++
		}
	}
	b.WriteString("];\n\n/// Go's `unicode.ToLower` for every character it changes, ordered by character.\n")
	b.WriteString("#[rustfmt::skip]\npub(super) static TO_LOWER: &[(char, char)] = &[\n")
	lowers := 0
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			continue
		}
		if l := unicode.ToLower(r); l != r {
			fmt.Fprintf(&b, "    (%s, %s),\n", octoRustChar(r), octoRustChar(l))
			lowers++
		}
	}
	b.WriteString("];\n\n/// Every character Go's `unicode.IsSpace` accepts.\n")
	b.WriteString("#[cfg(test)]\n#[rustfmt::skip]\npub(super) static IS_SPACE: &[char] = &[\n")
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if r >= 0xD800 && r <= 0xDFFF {
			continue
		}
		if unicode.IsSpace(r) {
			fmt.Fprintf(&b, "    %s,\n", octoRustChar(r))
		}
	}
	b.WriteString("];\n\n/// Go regexp's `\\p{L}\\p{N}` as the body of a character class.\n")
	b.WriteString("pub(super) const LETTER_OR_NUMBER: &str = r\"")
	start, prev := rune(-1), rune(-2)
	flush := func() {
		if start < 0 {
			return
		}
		if start == prev {
			fmt.Fprintf(&b, "\\x{%X}", start)
		} else {
			fmt.Fprintf(&b, "\\x{%X}-\\x{%X}", start, prev)
		}
	}
	for r := rune(0); r <= unicode.MaxRune; r++ {
		if unicode.In(r, unicode.L, unicode.N) {
			if r == prev+1 {
				prev = r
				continue
			}
			flush()
			start, prev = r, r
		}
	}
	flush()
	b.WriteString("\";\n")
	if err := os.WriteFile(path, []byte(b.String()), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Logf("go_tables.rs: %d folds, %d lowers, unicode %s", folds, lowers, unicode.Version)
}

func octoEntities(t *testing.T, file, path string) {
	fset := token.NewFileSet()
	f, err := parser.ParseFile(fset, file, nil, 0)
	if err != nil {
		t.Fatal(err)
	}
	values := map[string]string{}
	longest := 0
	ast.Inspect(f, func(n ast.Node) bool {
		spec, ok := n.(*ast.ValueSpec)
		if !ok || len(spec.Names) != 1 || len(spec.Values) != 1 {
			return true
		}
		name := spec.Names[0].Name
		if name != "entity" && name != "entity2" {
			return true
		}
		lit := spec.Values[0].(*ast.CompositeLit)
		for _, elt := range lit.Elts {
			kv := elt.(*ast.KeyValueExpr)
			key, err := strconv.Unquote(kv.Key.(*ast.BasicLit).Value)
			if err != nil {
				t.Fatal(err)
			}
			var value string
			switch v := kv.Value.(type) {
			case *ast.BasicLit:
				s, err := strconv.Unquote(v.Value)
				if err != nil {
					t.Fatal(err)
				}
				value = s
			case *ast.CompositeLit:
				for _, part := range v.Elts {
					s, err := strconv.Unquote(part.(*ast.BasicLit).Value)
					if err != nil {
						t.Fatal(err)
					}
					value += s
				}
			}
			if _, dup := values[key]; dup {
				t.Fatalf("entity %q in both tables", key)
			}
			values[key] = value
			if !strings.HasSuffix(key, ";") {
				longest = max(longest, len(key))
			}
		}
		return false
	})
	keys := make([]string, 0, len(values))
	for k := range values {
		keys = append(keys, k)
	}
	sort.Strings(keys)
	var b strings.Builder
	b.WriteString("//! The HTML named character references of golang.org/x/net/html v0.63.0 (`entity` and\n")
	b.WriteString("//! `entity2`), written by the lyrics oracle (`tools/octo_lyrics_oracle_test.go`); never edited\n")
	b.WriteString("//! by hand. A name ends in `;` unless the reference may be written without one.\n\n")
	fmt.Fprintf(&b, "/// The longest name without a trailing `;`, in bytes (Go's `longestEntityWithoutSemicolon`).\npub(super) const LONGEST_NAME: usize = %d;\n\n", longest)
	b.WriteString("/// Names to their text, ordered by name bytes.\n#[rustfmt::skip]\npub(super) static ENTITIES: &[(&str, &str)] = &[\n")
	for _, k := range keys {
		var v strings.Builder
		for _, r := range values[k] {
			fmt.Fprintf(&v, "\\u{%x}", r)
		}
		fmt.Fprintf(&b, "    (%q, \"%s\"),\n", k, v.String())
	}
	b.WriteString("];\n")
	if err := os.WriteFile(path, []byte(b.String()), 0o644); err != nil {
		t.Fatal(err)
	}
	t.Logf("entity_table.rs: %d names, longest %d", len(keys), longest)
}

func TestOctoLyricsOracle(t *testing.T) {
	out := os.Getenv("OCTO_ORACLE_OUT")
	if out == "" {
		t.Skip("OCTO_ORACLE_OUT not set")
	}
	mod := os.Getenv("GOMODCACHE")
	if mod == "" {
		mod = "/go/pkg/mod"
	}
	goroot := runtime.GOROOT()
	fixtures := os.Getenv("OCTO_FIXTURES")
	rng := rand.New(rand.NewPCG(2026, 1203))

	// The parse corpus: every input Navidrome's own tests gave a lyrics parser, the lyrics
	// fixtures, the authored extras, and seeded mutations of all of them.
	var seeds octoSeen
	for _, in := range octoRecorded(t, os.Getenv("OCTO_RECORDED")) {
		seeds.add(in.Lang, in.Text)
	}
	recorded := len(seeds.list)
	files, _ := filepath.Glob(filepath.Join(fixtures, "*"))
	more, _ := filepath.Glob(filepath.Join(fixtures, "lyrics", "*"))
	files = append(files, more...)
	sort.Strings(files)
	for _, file := range files {
		switch strings.ToLower(filepath.Ext(file)) {
		case ".lrc", ".elrc", ".ttml", ".srt", ".yaml", ".yml", ".txt":
			data, err := os.ReadFile(file)
			if err != nil {
				t.Fatal(err)
			}
			seeds.add("xxx", string(data))
			seeds.add("eng", string(data))
		}
	}
	for _, extra := range octoExtras {
		seeds.add("xxx", extra)
		seeds.add("Pt-BR ", extra)
	}
	seedTexts := octoTexts(seeds.list)
	langs := []string{"xxx", "eng", "", " ENG ", "por"}
	parse := seeds
	for i, m := range octoMutants(rng, seedTexts, 3, 4096) {
		parse.add(langs[i%len(langs)], m)
	}
	var parseCases []any
	for _, in := range parse.list {
		parseCases = append(parseCases, octoParseCase(in.Lang, in.Text))
	}
	t.Logf("parse: %d recorded, %d seeds", recorded, len(seeds.list))
	octoWrite(t, filepath.Join(out, "parse-v0.65.0.json"), parseCases)

	// SanitizeText: bluemonday's, x/net/html's and Go's html test literals, URLs from net/url's
	// tests inside the elements whose URLs bluemonday checks, the lyrics seeds, and mutations.
	var san octoSeen
	htmlLits := octoLiterals(t,
		filepath.Join(mod, "github.com/microcosm-cc/bluemonday@v1.0.27/*_test.go"),
		filepath.Join(mod, "golang.org/x/net@v0.63.0/html/token_test.go"),
		filepath.Join(mod, "golang.org/x/net@v0.63.0/html/escape_test.go"),
		filepath.Join(goroot, "src/html/escape_test.go"),
		"../utils/str/sanitize_strings_test.go",
	)
	for _, s := range htmlLits {
		san.add("", s)
	}
	var urlSet octoSeen
	for _, u := range octoLiterals(t, filepath.Join(goroot, "src/net/url/url_test.go")) {
		urlSet.add("", u)
		san.add("", "<a href=\""+u+"\">x</a>")
		san.add("", "<img src=\""+u+"\" alt=\"x\">")
		san.add("", "<blockquote cite='"+u+"'>q</blockquote>")
	}
	for _, m := range octoMutants(rng, octoTexts(urlSet.list), 2, 512) {
		urlSet.add("", m)
	}
	var urlCases []any
	for _, in := range urlSet.list {
		u, err := url.Parse(in.Text)
		if err != nil {
			urlCases = append(urlCases, map[string]any{"in": in.Text, "ok": false})
			continue
		}
		urlCases = append(urlCases, map[string]any{
			"in": in.Text, "ok": true, "scheme": u.Scheme, "host": u.Host, "string": u.String(),
		})
	}
	octoWrite(t, filepath.Join(out, "url-go1.27.json"), urlCases)
	for _, s := range seedTexts {
		san.add("", s)
	}
	htmlSeeds := octoTexts(san.list)
	for _, m := range octoMutants(rng, htmlSeeds, 1, 2048) {
		san.add("", m)
	}
	var sanCases []any
	for _, in := range san.list {
		sanCases = append(sanCases, octoSanitizeCase(in.Text))
	}
	octoWrite(t, filepath.Join(out, "sanitize-v0.65.0.json"), sanCases)

	// encoding/xml: Go's own test documents, the TTML seeds and mutations of both.
	var xmlSet octoSeen
	var ttmlSeeds []string
	for _, s := range octoLiterals(t,
		filepath.Join(goroot, "src/encoding/xml/xml_test.go"),
		filepath.Join(goroot, "src/encoding/xml/read_test.go"),
	) {
		if strings.Contains(s, "<") {
			xmlSet.add("", s)
		}
	}
	xmlLits := octoTexts(xmlSet.list)
	for _, s := range seedTexts {
		if strings.Contains(s, "<") {
			xmlSet.add("", s)
			ttmlSeeds = append(ttmlSeeds, s)
		}
	}
	for _, m := range octoMutants(rng, ttmlSeeds, 6, 8192) {
		xmlSet.add("", m)
	}
	for _, m := range octoMutants(rng, xmlLits, 1, 2048) {
		xmlSet.add("", m)
	}
	var xmlCases []any
	for _, in := range xmlSet.list {
		xmlCases = append(xmlCases, map[string]any{"in": in.Text, "tokens": octoXMLTokens(in.Text)})
	}
	octoWrite(t, filepath.Join(out, "xml-go1.27.json"), xmlCases)

	// yaml.v3: its own test documents, the Lyricsfile seeds and mutations of both.
	var yamlSet octoSeen
	for _, s := range octoLiterals(t,
		filepath.Join(mod, "gopkg.in/yaml.v3@v3.0.1/decode_test.go"),
		filepath.Join(mod, "gopkg.in/yaml.v3@v3.0.1/node_test.go"),
		filepath.Join(mod, "gopkg.in/yaml.v3@v3.0.1/encode_test.go"),
		filepath.Join(mod, "gopkg.in/yaml.v3@v3.0.1/limit_test.go"),
	) {
		yamlSet.add("", s)
	}
	yamlLits := octoTexts(yamlSet.list)
	var lyricsfileSeeds []string
	for _, s := range seedTexts {
		if strings.Contains(s, "version") {
			yamlSet.add("", s)
			lyricsfileSeeds = append(lyricsfileSeeds, s)
		}
	}
	for _, m := range octoMutants(rng, lyricsfileSeeds, 12, 8192) {
		yamlSet.add("", m)
	}
	for _, m := range octoMutants(rng, yamlLits, 1, 1024) {
		yamlSet.add("", m)
	}
	var yamlCases []any
	for _, in := range yamlSet.list {
		yamlCases = append(yamlCases, octoYAMLCase(in.Text))
	}
	octoWrite(t, filepath.Join(out, "yaml-v3.0.1.json"), yamlCases)

	octoWrite(t, filepath.Join(out, "strconv-go1.27.json"), octoStrconvCases(t, rng, goroot))
	octoWrite(t, filepath.Join(out, "sort-go1.27.json"), octoSortCases(rng))

	octoTables(t, filepath.Join(out, "go_tables.rs"))
	octoEntities(t, filepath.Join(mod, "golang.org/x/net@v0.63.0/html/entity.go"), filepath.Join(out, "entity_table.rs"))
}
