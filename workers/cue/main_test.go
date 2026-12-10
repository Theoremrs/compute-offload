package main

import (
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"runtime/debug"
	"strings"
	"testing"
	"time"
)

const testEngineVersion = "v0.17.1"

func expectedManifest() hello {
	return hello{
		Type:                    "hello",
		Protocol:                1,
		Capability:              "structured_problem.prepare",
		OperationVersion:        1,
		Engine:                  "cue",
		EngineVersion:           testEngineVersion,
		AdapterVersion:          1,
		MaxFields:               128,
		MaxObservationsPerField: 32,
	}
}

func prepareFrame(fields string) string {
	return fmt.Sprintf("{\"type\":\"prepare\",\"request_id\":\"prepared:1\",\"fields\":%s}\n", fields)
}

func assess(t *testing.T, fields string) []fieldResult {
	t.Helper()
	var output bytes.Buffer
	if err := serve(strings.NewReader(prepareFrame(fields)), &output, testEngineVersion); err != nil {
		t.Fatal(err)
	}
	frames := json.NewDecoder(&output)
	var advertised hello
	if err := frames.Decode(&advertised); err != nil {
		t.Fatal(err)
	}
	if advertised != expectedManifest() {
		t.Fatalf("unexpected manifest: %+v", advertised)
	}
	var response result
	if err := frames.Decode(&response); err != nil {
		t.Fatal(err)
	}
	if response.Type != "result" || response.RequestID != "prepared:1" {
		t.Fatalf("unexpected response: %+v", response)
	}
	if err := frames.Decode(new(any)); err != io.EOF {
		t.Fatalf("expected clean EOF after the result, got %v", err)
	}
	return response.Fields
}

func TestCUEDomainAndExactValues(t *testing.T) {
	maxDecimalA := "1." + strings.Repeat("0", 125) + "1"
	maxDecimalB := "1." + strings.Repeat("0", 125) + "2"
	negMaxInt := "-" + strings.Repeat("9", 127)
	tests := []struct {
		name  string
		field string
		want  assessment
	}{
		{"vacuous incomplete", `{"id":"field:price","kind":"text","nullable":false,"default":null,"observations":[]}`,
			assessment{true, true, true}},
		{"large integer conflict", `{"id":"field:price","kind":"integer","nullable":false,"observations":[{"kind":"integer","value":"9007199254740992"},{"kind":"integer","value":"9007199254740993"}]}`,
			assessment{true, false, true}},
		{"large integer bounds inclusive", `{"id":"field:price","kind":"integer","nullable":false,"minimum":"9007199254740993","maximum":"9007199254740993","observations":[{"kind":"integer","value":"9007199254740993"}]}`,
			assessment{true, true, true}},
		{"large integer outside bound", `{"id":"field:price","kind":"integer","nullable":false,"minimum":"9007199254740993","observations":[{"kind":"integer","value":"9007199254740992"}]}`,
			assessment{true, false, true}},
		{"large negative integer bounds", fmt.Sprintf(`{"id":"field:price","kind":"integer","nullable":false,"minimum":%q,"maximum":%q,"observations":[{"kind":"integer","value":%q}]}`, negMaxInt, negMaxInt, negMaxInt),
			assessment{true, true, true}},
		{"negative zero integer equals zero", `{"id":"field:price","kind":"integer","nullable":false,"minimum":"0","maximum":"0","observations":[{"kind":"integer","value":"-0"},{"kind":"integer","value":"0"}]}`,
			assessment{true, true, true}},
		{"equivalent exact decimals", `{"id":"field:price","kind":"decimal","nullable":false,"minimum":"1.00","maximum":"1.0","observations":[{"kind":"decimal","value":"1.00"},{"kind":"decimal","value":"1.0"}]}`,
			assessment{true, true, true}},
		{"negative zero decimal equals zero", `{"id":"field:price","kind":"decimal","nullable":false,"minimum":"0.0","maximum":"0.00","observations":[{"kind":"decimal","value":"-0.0"},{"kind":"decimal","value":"0.00"}]}`,
			assessment{true, true, true}},
		{"distinct high precision decimals", `{"id":"field:price","kind":"decimal","nullable":false,"observations":[{"kind":"decimal","value":"1.00000000000000000000000000001"},{"kind":"decimal","value":"1.00000000000000000000000000002"}]}`,
			assessment{true, false, true}},
		{"max length decimals remain distinct", fmt.Sprintf(`{"id":"field:price","kind":"decimal","nullable":false,"observations":[{"kind":"decimal","value":%q},{"kind":"decimal","value":%q}]}`, maxDecimalA, maxDecimalB),
			assessment{true, false, true}},
		{"max length decimal bounds inverted", fmt.Sprintf(`{"id":"field:price","kind":"decimal","nullable":false,"minimum":%q,"maximum":%q,"observations":[]}`, maxDecimalB, maxDecimalA),
			assessment{false, true, true}},
		{"contradictory bounds despite nullable field", `{"id":"field:price","kind":"integer","nullable":true,"minimum":"5","maximum":"2","observations":[{"kind":"null"}]}`,
			assessment{false, true, true}},
		{"contradictory nullable bounds reject nonnull observation and default", `{"id":"field:price","kind":"integer","nullable":true,"minimum":"5","maximum":"2","default":{"kind":"integer","value":"3"},"observations":[{"kind":"integer","value":"3"}]}`,
			assessment{false, false, false}},
		{"contradictory nonnullable bounds reject observation and default", `{"id":"field:price","kind":"integer","nullable":false,"minimum":"5","maximum":"2","default":{"kind":"integer","value":"3"},"observations":[{"kind":"integer","value":"3"}]}`,
			assessment{false, false, false}},
		{"explicit nullable null", `{"id":"field:price","kind":"text","nullable":true,"observations":[{"kind":"null"}]}`,
			assessment{true, true, true}},
		{"explicit nonnullable null", `{"id":"field:price","kind":"text","nullable":false,"observations":[{"kind":"null"}]}`,
			assessment{true, false, true}},
		{"explicit false", `{"id":"field:price","kind":"boolean","nullable":false,"observations":[{"kind":"boolean","value":false}]}`,
			assessment{true, true, true}},
		{"explicit empty string", `{"id":"field:price","kind":"text","nullable":false,"observations":[{"kind":"text","value":""}]}`,
			assessment{true, true, true}},
		{"text is data", `{"id":"field:price","kind":"text","nullable":false,"observations":[{"kind":"text","value":"\" | _|_ // 日本語\u0000"}]}`,
			assessment{true, true, true}},
		{"max length text accepted", fmt.Sprintf(`{"id":"field:price","kind":"text","nullable":false,"observations":[{"kind":"text","value":%q}]}`, strings.Repeat("a", maxTextBytes)),
			assessment{true, true, true}},
		{"mismatched kind decimal for integer", `{"id":"field:price","kind":"integer","nullable":false,"observations":[{"kind":"decimal","value":"1.0"}]}`,
			assessment{true, false, true}},
		{"mismatched kind integer for decimal", `{"id":"field:price","kind":"decimal","nullable":false,"observations":[{"kind":"integer","value":"1"}]}`,
			assessment{true, false, true}},
		{"default does not unify with authoritative observation", `{"id":"field:price","kind":"integer","nullable":false,"minimum":"2","default":{"kind":"integer","value":"2"},"observations":[{"kind":"integer","value":"3"}]}`,
			assessment{true, true, true}},
		{"inadmissible default independent of valid observation", `{"id":"field:price","kind":"integer","nullable":false,"minimum":"2","default":{"kind":"integer","value":"1"},"observations":[{"kind":"integer","value":"3"}]}`,
			assessment{true, true, false}},
		{"nullable default null allowed when nullable", `{"id":"field:price","kind":"integer","nullable":true,"minimum":"2","default":{"kind":"null"},"observations":[]}`,
			assessment{true, true, true}},
		{"nullable default null rejected when nonnullable", `{"id":"field:price","kind":"integer","nullable":false,"minimum":"2","default":{"kind":"null"},"observations":[]}`,
			assessment{true, true, false}},
	}
	for _, test := range tests {
		t.Run(test.name, func(t *testing.T) {
			got := assess(t, "["+test.field+"]")
			if len(got) != 1 || got[0].ID != "field:price" || got[0].assessment != test.want {
				t.Fatalf("got %+v, want %+v", got, test.want)
			}
		})
	}
}

func TestDiscoveryExitsCleanlyWithoutRequest(t *testing.T) {
	var output bytes.Buffer
	if err := serve(strings.NewReader(""), &output, testEngineVersion); err != nil {
		t.Fatal(err)
	}
	frames := json.NewDecoder(&output)
	var advertised hello
	if err := frames.Decode(&advertised); err != nil || advertised != expectedManifest() {
		t.Fatalf("got %+v and %v", advertised, err)
	}
	if err := frames.Decode(new(any)); err != io.EOF {
		t.Fatalf("expected clean EOF after hello, got %v", err)
	}
}

func TestResultDoesNotWaitForInputEOF(t *testing.T) {
	input, writer := io.Pipe()
	defer input.Close()
	defer writer.Close()
	done := make(chan error, 1)
	go func() {
		done <- serve(input, io.Discard, testEngineVersion)
	}()
	if _, err := io.WriteString(writer, prepareFrame(`[{"id":"field:price","kind":"boolean","nullable":false,"observations":[]}]`)); err != nil {
		t.Fatal(err)
	}
	select {
	case err := <-done:
		if err != nil {
			t.Fatal(err)
		}
	case <-time.After(5 * time.Second):
		t.Fatal("worker waited for stdin EOF after receiving a complete request")
	}
}

func TestMalformedProtocolDoesNotProduceResult(t *testing.T) {
	invalidScalar := func(s string) string {
		return prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"nullable\":false,\"observations\":[" + s + "]}]")
	}
	const basicField = `{"id":"field:price","kind":"integer","nullable":false,"observations":[]}`
	tooMany := func(n int, content string) string {
		return strings.TrimSuffix(strings.Repeat(content+",", n), ",")
	}
	tests := []string{
		"\n",
		"\xff\n",
		prepareFrame("[]"),
		strings.TrimSuffix(prepareFrame("[]"), "\n"),
		strings.Repeat(" ", (1<<20)+1) + "\n",
		strings.TrimSuffix(prepareFrame("[]"), "\n") + "{}\n",
		"{\"type\":\"other\",\"request_id\":\"1\",\"fields\":[" + basicField + "]}\n",
		"{\"type\":\"prepare\",\"request_id\":\"\",\"fields\":[" + basicField + "]}\n",
		"{\"type\":\"prepare\",\"request_id\":\"" + strings.Repeat("r", 129) + "\",\"fields\":[" + basicField + "]}\n",
		"{\"type\":\"prepare\",\"request_id\":\"1\",\"fields\":null}\n",
		prepareFrame("[null]"),
		prepareFrame(`[{"kind":"integer","nullable":false,"observations":[]}]`),
		prepareFrame(`[{"id":"","kind":"integer","nullable":false,"observations":[]}]`),
		prepareFrame(`[{"id":"-bad","kind":"integer","nullable":false,"observations":[]}]`),
		prepareFrame(`[{"id":"field 日本語","kind":"integer","nullable":false,"observations":[]}]`),
		prepareFrame(`[{"id":"` + strings.Repeat("x", 129) + `","kind":"integer","nullable":false,"observations":[]}]`),
		prepareFrame("[" + basicField + "," + basicField + "]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"float\",\"nullable\":false,\"observations\":[]}]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"observations\":[]}]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"nullable\":null,\"observations\":[]}]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"nullable\":false,\"observations\":null}]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"boolean\",\"nullable\":false,\"minimum\":\"0\",\"observations\":[]}]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"nullable\":false,\"minimum\":\"0 | _\",\"observations\":[]}]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"nullable\":false,\"maximum\":\"0 | _\",\"observations\":[]}]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"nullable\":false,\"default\":{\"kind\":\"integer\",\"value\":\"01\"},\"observations\":[]}]"),
		prepareFrame("[" + tooMany(129, basicField) + "]"),
		prepareFrame("[{\"id\":\"field:price\",\"kind\":\"integer\",\"nullable\":false,\"observations\":[" + tooMany(33, "{\"kind\":\"integer\",\"value\":\"1\"}") + "]}]"),
		invalidScalar("{\"kind\":\"integer\",\"value\":\"0 | _\"}"),
		invalidScalar("{\"kind\":\"decimal\",\"value\":\"1e2\"}"),
		invalidScalar("{\"kind\":\"integer\",\"value\":\"01\"}"),
		invalidScalar("{\"kind\":\"integer\",\"value\":9007199254740993}"),
		invalidScalar("{\"kind\":\"boolean\",\"value\":null}"),
		invalidScalar("{\"kind\":\"text\",\"value\":null}"),
		invalidScalar("{\"kind\":\"text\",\"value\":\"" + strings.Repeat("a", maxTextBytes+1) + "\"}"),
		invalidScalar("{\"kind\":\"null\",\"value\":null}"),
		invalidScalar("{\"kind\":\"integer\",\"value\":\"1\",\"extra\":true}"),
		invalidScalar("{\"kind\":\"integer\",\"value\":\"" + strings.Repeat("9", 129) + "\"}"),
	}
	for i, test := range tests {
		var output bytes.Buffer
		if err := serve(strings.NewReader(test), &output, testEngineVersion); err == nil {
			t.Fatalf("malformed case %d accepted", i)
		}
		if bytes.Count(output.Bytes(), []byte("\n")) != 1 {
			t.Fatalf("malformed case %d produced an unexpected result frame", i)
		}
	}
}

func TestFrameLimitIncludesFullMegabyteOfJSON(t *testing.T) {
	request := strings.TrimSuffix(prepareFrame(`[{"id":"field:price","kind":"boolean","nullable":false,"observations":[]}]`), "\n")
	input := request + strings.Repeat(" ", (1<<20)-len(request)) + "\n"
	var output bytes.Buffer
	if err := serve(strings.NewReader(input), &output, testEngineVersion); err != nil {
		t.Fatal(err)
	}
	if bytes.Count(output.Bytes(), []byte("\n")) != 2 {
		t.Fatal("expected two newline-delimited frames")
	}
}

func TestMaximumFieldAndObservationCounts(t *testing.T) {
	value := strings.Repeat("9", 128)
	observation := fmt.Sprintf(`{"kind":"integer","value":%q}`, value)
	observations := strings.TrimSuffix(strings.Repeat(observation+",", 32), ",")
	fields := make([]string, 128)
	for i := range fields {
		fields[i] = fmt.Sprintf(`{"id":"field-%d","kind":"integer","nullable":false,"minimum":%q,"maximum":%q,"observations":[%s]}`, i, value, value, observations)
	}
	results := assess(t, "["+strings.Join(fields, ",")+"]")
	if len(results) != 128 {
		t.Fatalf("expected 128 positional assessments, got %d", len(results))
	}
	for i, result := range results {
		if result.ID != fmt.Sprintf("field-%d", i) || result.assessment != (assessment{true, true, true}) {
			t.Errorf("field %d: large exact integer did not satisfy identical bounds", i)
		}
	}
}

func TestFieldIdentityAcceptsRustGrammarAndByteLimit(t *testing.T) {
	longID := strings.Repeat("z", 128)
	reqID := strings.Repeat("r", 128)
	frame := fmt.Sprintf(
		"{\"type\":\"prepare\",\"request_id\":%q,\"fields\":[{\"id\":\"Z._:/-\",\"kind\":\"text\",\"nullable\":false,\"observations\":[]},{\"id\":%q,\"kind\":\"integer\",\"nullable\":false,\"observations\":[]}]}\n",
		reqID,
		longID,
	)
	var output bytes.Buffer
	if err := serve(strings.NewReader(frame), &output, testEngineVersion); err != nil {
		t.Fatal(err)
	}
	frames := json.NewDecoder(&output)
	var advertised hello
	if err := frames.Decode(&advertised); err != nil || advertised != expectedManifest() {
		t.Fatalf("unexpected manifest: %+v (%v)", advertised, err)
	}
	var response result
	if err := frames.Decode(&response); err != nil || response.RequestID != reqID {
		t.Fatalf("unexpected response: %+v (%v)", response, err)
	}
	if len(response.Fields) != 2 || response.Fields[0].ID != "Z._:/-" || response.Fields[1].ID != longID {
		t.Fatalf("unexpected field identities: %+v", response.Fields)
	}
}

type failAfterWriter struct {
	remaining int
}

func (w *failAfterWriter) Write(p []byte) (int, error) {
	if len(p) > w.remaining {
		return 0, errors.New("broken output pipe")
	}
	w.remaining -= len(p)
	return len(p), nil
}

func TestRunAndBuildInfoValidation(t *testing.T) {
	validInfo := func() (*debug.BuildInfo, bool) {
		return &debug.BuildInfo{
			Deps: []*debug.Module{
				{Path: "example.com/other", Version: "v1.0.0"},
				{Path: cueModule, Version: testEngineVersion},
			},
		}, true
	}

	var stdout, stderr bytes.Buffer
	if code := run(strings.NewReader(""), &stdout, &stderr, validInfo); code != 0 || stderr.Len() != 0 {
		t.Fatalf("expected exit 0 with empty stderr, got code=%d stderr=%q", code, stderr.String())
	}

	stderr.Reset()
	if code := run(strings.NewReader("\n"), io.Discard, &stderr, validInfo); code != 1 || !strings.Contains(stderr.String(), "cue worker:") {
		t.Fatalf("expected exit 1 on malformed request, got code=%d stderr=%q", code, stderr.String())
	}

	invalidInfos := []func() (*debug.BuildInfo, bool){
		func() (*debug.BuildInfo, bool) {
			info, _ := validInfo()
			return info, false
		},
		func() (*debug.BuildInfo, bool) {
			return &debug.BuildInfo{Deps: []*debug.Module{{Path: "example.com/other", Version: testEngineVersion}}}, true
		},
		func() (*debug.BuildInfo, bool) {
			return &debug.BuildInfo{Deps: []*debug.Module{{Path: cueModule, Version: testEngineVersion, Replace: &debug.Module{Path: "fork"}}}}, true
		},
		func() (*debug.BuildInfo, bool) {
			return &debug.BuildInfo{Deps: []*debug.Module{{Path: cueModule, Version: ""}}}, true
		},
	}
	for i, readInfo := range invalidInfos {
		var out, errOut bytes.Buffer
		if code := run(strings.NewReader(""), &out, &errOut, readInfo); code != 1 || out.Len() != 0 || !strings.Contains(errOut.String(), "missing pinned CUE build metadata") {
			t.Fatalf("case %d: expected exit 1 without manifest output, got code=%d out=%q err=%q", i, code, out.String(), errOut.String())
		}
	}

	// Verify output encode failure paths in serve (both manifest and result frames).
	if err := serve(strings.NewReader(""), &failAfterWriter{remaining: 0}, testEngineVersion); err == nil {
		t.Fatal("expected manifest encode failure")
	}
	var manifestBuf bytes.Buffer
	_ = json.NewEncoder(&manifestBuf).Encode(expectedManifest())
	req := prepareFrame(`[{"id":"field:price","kind":"boolean","nullable":false,"observations":[]}]`)
	if err := serve(strings.NewReader(req), &failAfterWriter{remaining: manifestBuf.Len()}, testEngineVersion); err == nil {
		t.Fatal("expected result encode failure")
	}
}
