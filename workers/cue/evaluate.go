package main

import (
	"encoding/json"
	"errors"
	"regexp"

	"cuelang.org/go/cue"
)

var (
	integerPattern = regexp.MustCompile(`^-?(0|[1-9][0-9]*)$`)
	decimalPattern = regexp.MustCompile(`^-?(0|[1-9][0-9]*)\.[0-9]+$`)
)

type field struct {
	ID           string   `json:"id"`
	Kind         string   `json:"kind"`
	Nullable     *bool    `json:"nullable"`
	Minimum      *string  `json:"minimum"`
	Maximum      *string  `json:"maximum"`
	Default      *scalar  `json:"default"`
	Observations []scalar `json:"observations"`
}

type scalar struct {
	Kind  string          `json:"kind"`
	Value json.RawMessage `json:"value"`
}

type assessment struct {
	DomainValid       bool `json:"domain_valid"`
	ObservationsValid bool `json:"observations_valid"`
	DefaultValid      bool `json:"default_valid"`
}

func (f field) assess(ctx *cue.Context) (assessment, error) {
	if f.Nullable == nil || f.Observations == nil || len(f.Observations) > maxObservationsPerField {
		return assessment{}, errors.New("expected nullable and an array of at most 32 observations")
	}
	nonNullDomain, domain, err := f.compileDomain(ctx)
	if err != nil {
		return assessment{}, err
	}
	observed, err := unifyObservations(ctx, domain, f.Observations)
	if err != nil {
		return assessment{}, err
	}

	defaultValid := true
	if f.Default != nil {
		value, err := f.Default.concreteValue(ctx)
		if err != nil {
			return assessment{}, err
		}
		defaultValid = domain.Unify(value).Validate() == nil
	}
	return assessment{
		DomainValid:       nonNullDomain.Validate() == nil,
		ObservationsValid: len(f.Observations) == 0 || observed.Validate() == nil,
		DefaultValid:      defaultValid,
	}, nil
}

func (f field) compileDomain(ctx *cue.Context) (cue.Value, cue.Value, error) {
	expression, err := f.constraintExpression()
	if err != nil {
		return cue.Value{}, cue.Value{}, err
	}
	nonNull := ctx.CompileString(expression)
	if *f.Nullable {
		return nonNull, ctx.CompileString("(" + expression + ") | null"), nil
	}
	return nonNull, nonNull, nil
}

func unifyObservations(ctx *cue.Context, domain cue.Value, observations []scalar) (cue.Value, error) {
	observed := domain
	for _, scalar := range observations {
		value, err := scalar.concreteValue(ctx)
		if err != nil {
			return cue.Value{}, err
		}
		observed = observed.Unify(value)
	}
	return observed, nil
}

func (f field) constraintExpression() (string, error) {
	var primitive string
	switch f.Kind {
	case "boolean":
		primitive = "bool"
	case "text":
		primitive = "string"
	case "integer":
		primitive = "int"
	case "decimal":
		primitive = "float"
	default:
		return "", errors.New("unknown field kind")
	}
	expression, err := withBound(primitive, " & >=", f.Kind, f.Minimum)
	if err != nil {
		return "", err
	}
	return withBound(expression, " & <=", f.Kind, f.Maximum)
}

func withBound(expression, operator, kind string, value *string) (string, error) {
	if value == nil {
		return expression, nil
	}
	if !validNumber(kind, *value) {
		return "", errors.New("numeric bounds must match the declared field kind")
	}
	return expression + operator + *value, nil
}

func (s scalar) concreteValue(ctx *cue.Context) (cue.Value, error) {
	switch s.Kind {
	case "null":
		if s.Value == nil {
			return ctx.CompileString("null"), nil
		}
	case "boolean":
		if value, ok := scalarData[bool](s.Value); ok {
			return ctx.Encode(value), nil
		}
	case "text":
		if value, ok := scalarData[string](s.Value); ok && len(value) <= maxTextBytes {
			return ctx.Encode(value), nil
		}
	case "integer", "decimal":
		return s.numericValue(ctx)
	}
	return cue.Value{}, errors.New("invalid tagged scalar")
}

func (s scalar) numericValue(ctx *cue.Context) (cue.Value, error) {
	value, ok := scalarData[string](s.Value)
	if !ok || !validNumber(s.Kind, value) {
		return cue.Value{}, errors.New("invalid exact numeric scalar")
	}
	return ctx.CompileString(value), nil
}

func scalarData[T any](raw json.RawMessage) (T, bool) {
	var value *T
	if err := json.Unmarshal(raw, &value); err == nil && value != nil {
		return *value, true
	}
	var zero T
	return zero, false
}

// Only these validated numeric literals flow into CUE expressions. Strings and
// booleans use Encode, so field data cannot be interpreted as CUE source.
func validNumber(kind, value string) bool {
	if len(value) > 128 {
		return false
	}
	switch kind {
	case "integer":
		return integerPattern.MatchString(value)
	case "decimal":
		return decimalPattern.MatchString(value)
	default:
		return false
	}
}
