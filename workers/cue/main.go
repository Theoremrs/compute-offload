// Worker cue prepares a single fragment of typed scalar problem fields.
package main

import (
	"bufio"
	"bytes"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"os"
	"regexp"
	"runtime/debug"
	"unicode/utf8"

	"cuelang.org/go/cue/cuecontext"
)

const (
	cueModule               = "cuelang.org/go"
	maxFrameBytes           = 1 << 20
	maxFields               = 128
	maxObservationsPerField = 32
	maxTextBytes            = 32768
)

type hello struct {
	Type                    string `json:"type"`
	Protocol                int    `json:"protocol"`
	Capability              string `json:"capability"`
	OperationVersion        int    `json:"operation_version"`
	Engine                  string `json:"engine"`
	EngineVersion           string `json:"engine_version"`
	AdapterVersion          int    `json:"adapter_version"`
	MaxFields               int    `json:"max_fields"`
	MaxObservationsPerField int    `json:"max_observations_per_field"`
}

func manifest(version string) hello {
	return hello{
		Type: "hello", Protocol: 1, Capability: "structured_problem.prepare",
		OperationVersion: 1, Engine: "cue", EngineVersion: version, AdapterVersion: 1,
		MaxFields: maxFields, MaxObservationsPerField: maxObservationsPerField,
	}
}

type request struct {
	Type      string  `json:"type"`
	RequestID string  `json:"request_id"`
	Fields    []field `json:"fields"`
}

type result struct {
	Type      string        `json:"type"`
	RequestID string        `json:"request_id"`
	Fields    []fieldResult `json:"fields"`
}

type fieldResult struct {
	ID string `json:"id"`
	assessment
}

func main() {
	os.Exit(run(os.Stdin, os.Stdout, os.Stderr, debug.ReadBuildInfo))
}

func run(input io.Reader, output, errOut io.Writer, readInfo func() (*debug.BuildInfo, bool)) int {
	version, err := cueVersion(readInfo())
	if err == nil {
		err = serve(input, output, version)
	}
	if err != nil {
		fmt.Fprintln(errOut, "cue worker:", err)
		return 1
	}
	return 0
}

func cueVersion(info *debug.BuildInfo, ok bool) (string, error) {
	if ok {
		for _, dep := range info.Deps {
			if dep.Path == cueModule && dep.Replace == nil && dep.Version != "" {
				return dep.Version, nil
			}
		}
	}
	return "", errors.New("missing pinned CUE build metadata")
}

func serve(input io.Reader, output io.Writer, version string) error {
	encoder := json.NewEncoder(output)
	if err := encoder.Encode(manifest(version)); err != nil {
		return errors.New("could not send worker manifest")
	}
	frame, err := bufio.NewReaderSize(input, maxFrameBytes+1).ReadSlice('\n')
	if err == io.EOF && len(frame) == 0 {
		return nil // Discovery closes stdin after reading the manifest.
	}
	if err != nil {
		return errors.New("expected a complete request frame of at most 1 MiB")
	}
	req, err := decodeRequest(frame)
	if err != nil {
		return err
	}

	ctx := cuecontext.New()
	fields := make([]fieldResult, len(req.Fields))
	for i, field := range req.Fields {
		facts, err := field.assess(ctx)
		if err != nil {
			return fmt.Errorf("field %d: %w", i, err)
		}
		fields[i] = fieldResult{ID: field.ID, assessment: facts}
	}
	if err := encoder.Encode(result{Type: "result", RequestID: req.RequestID, Fields: fields}); err != nil {
		return errors.New("could not send worker result")
	}
	return nil
}

func decodeRequest(frame []byte) (request, error) {
	req, err := parseRequestFrame(frame)
	if err != nil {
		return request{}, err
	}
	if err := validateRequestHeader(req); err != nil {
		return request{}, err
	}
	if err := checkFieldIDs(req.Fields); err != nil {
		return request{}, err
	}
	return req, nil
}

func parseRequestFrame(frame []byte) (request, error) {
	var req request
	decoder := json.NewDecoder(bytes.NewReader(frame))
	decoder.DisallowUnknownFields()
	if !utf8.Valid(frame) || decoder.Decode(&req) != nil || len(bytes.TrimSpace(frame[decoder.InputOffset():])) != 0 {
		return request{}, errors.New("invalid preparation request JSON")
	}
	return req, nil
}

func validateRequestHeader(req request) error {
	if req.Type != "prepare" || req.RequestID == "" || len(req.RequestID) > 128 {
		return errors.New("invalid request type or identity")
	}
	if len(req.Fields) == 0 || len(req.Fields) > maxFields {
		return errors.New("expected an array of 1 to 128 fields")
	}
	return nil
}

var fieldIDPattern = regexp.MustCompile(`^[A-Za-z0-9][A-Za-z0-9._:/-]{0,127}$`)

func checkFieldIDs(fields []field) error {
	seen := make(map[string]struct{}, len(fields))
	for i, field := range fields {
		if _, found := seen[field.ID]; found || !fieldIDPattern.MatchString(field.ID) {
			return fmt.Errorf("field %d has an invalid or duplicate id", i)
		}
		seen[field.ID] = struct{}{}
	}
	return nil
}
