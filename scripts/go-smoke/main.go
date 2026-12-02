// Go client smoke test: runs cloud.google.com/go/spanner against SPANNER_EMULATOR_HOST.
//
//	SPANNER_EMULATOR_HOST=127.0.0.1:9010 go run . [-project p] [-instance i]
//
// Covers instance and database admin, DDL (with a proto bundle), mutations, read-write
// transactions with DML and BatchUpdate, reads by key and by index, query parameters of every
// Spanner type, stale reads, partitioned DML, BatchWrite, multiplexed sessions and the retry of an
// aborted transaction. It also passes against the official emulator.
package main

import (
	"context"
	"flag"
	"fmt"
	"math/big"
	"os"
	"reflect"
	"runtime/debug"
	"strings"
	"sync/atomic"
	"time"

	"cloud.google.com/go/civil"
	"cloud.google.com/go/spanner"
	database "cloud.google.com/go/spanner/admin/database/apiv1"
	"cloud.google.com/go/spanner/admin/database/apiv1/databasepb"
	instance "cloud.google.com/go/spanner/admin/instance/apiv1"
	"cloud.google.com/go/spanner/admin/instance/apiv1/instancepb"
	sapi "cloud.google.com/go/spanner/apiv1"
	"cloud.google.com/go/spanner/apiv1/spannerpb"
	"google.golang.org/api/option"
	"google.golang.org/grpc"
	"google.golang.org/grpc/codes"
	"google.golang.org/grpc/credentials/insecure"
	"google.golang.org/protobuf/proto"
	"google.golang.org/protobuf/reflect/protodesc"
	"google.golang.org/protobuf/types/descriptorpb"
	"google.golang.org/protobuf/types/known/durationpb"
	"google.golang.org/protobuf/types/known/structpb"
)

var ddl = []string{
	"CREATE PROTO BUNDLE (`google.protobuf.Duration`, `google.protobuf.NullValue`)",
	`CREATE TABLE Singers (
		SingerId INT64 NOT NULL,
		Name STRING(MAX),
		Score FLOAT64,
		Info JSON,
		Fee NUMERIC,
		Tags ARRAY<STRING(MAX)>,
		Length ` + "`google.protobuf.Duration`" + `,
		Kind ` + "`google.protobuf.NullValue`" + `,
	) PRIMARY KEY (SingerId)`,
	"CREATE INDEX SingersByName ON Singers(Name)",
	"CREATE TABLE Counters (Id INT64 NOT NULL, N INT64 NOT NULL) PRIMARY KEY (Id)",
}

func main() {
	project := flag.String("project", "test-project", "project id")
	instanceID := flag.String("instance", "go-smoke", "instance id, created if missing")
	flag.Parse()
	if os.Getenv("SPANNER_EMULATOR_HOST") == "" {
		fail("set SPANNER_EMULATOR_HOST")
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Minute)
	defer cancel()
	start := time.Now()

	instName := fmt.Sprintf("projects/%s/instances/%s", *project, *instanceID)
	dbName := fmt.Sprintf("%s/databases/go-smoke-%d", instName, time.Now().UnixNano()%1_000_000)

	step("instance admin")
	ia, err := instance.NewInstanceAdminClient(ctx)
	check(err)
	defer ia.Close()
	if _, err := ia.GetInstance(ctx, &instancepb.GetInstanceRequest{Name: instName}); err != nil {
		op, err := ia.CreateInstance(ctx, &instancepb.CreateInstanceRequest{
			Parent:     "projects/" + *project,
			InstanceId: *instanceID,
			Instance: &instancepb.Instance{
				Config:      fmt.Sprintf("projects/%s/instanceConfigs/emulator-config", *project),
				DisplayName: "Go smoke",
				NodeCount:   1,
			},
		})
		check(err)
		_, err = op.Wait(ctx)
		check(err)
		fmt.Println("created", instName)
	}
	inst, err := ia.GetInstance(ctx, &instancepb.GetInstanceRequest{Name: instName})
	check(err)
	expect("instance name", inst.Name, instName)

	step("database admin and DDL")
	da, err := database.NewDatabaseAdminClient(ctx)
	check(err)
	defer da.Close()
	descriptors := protoDescriptors()
	parts := strings.Split(dbName, "/")
	op, err := da.CreateDatabase(ctx, &databasepb.CreateDatabaseRequest{
		Parent:           instName,
		CreateStatement:  "CREATE DATABASE `" + parts[len(parts)-1] + "`",
		ExtraStatements:  ddl[:2],
		ProtoDescriptors: descriptors,
	})
	check(err)
	_, err = op.Wait(ctx)
	check(err)
	defer func() {
		check(da.DropDatabase(context.Background(), &databasepb.DropDatabaseRequest{Database: dbName}))
		fmt.Println("dropped", dbName)
	}()
	uop, err := da.UpdateDatabaseDdl(ctx, &databasepb.UpdateDatabaseDdlRequest{Database: dbName, Statements: ddl[2:]})
	check(err)
	check(uop.Wait(ctx))
	got, err := da.GetDatabaseDdl(ctx, &databasepb.GetDatabaseDdlRequest{Database: dbName})
	check(err)
	expect("DDL statements", len(got.Statements), len(ddl))
	fmt.Printf("%d statements, proto descriptors %d bytes\n", len(got.Statements), len(got.ProtoDescriptors))

	// Records the session RPCs the client sends, to check that it only uses a multiplexed session.
	var muxCreated, pooledCreated atomic.Int32
	sessions := func(ctx context.Context, method string, req, reply any, cc *grpc.ClientConn, invoker grpc.UnaryInvoker, opts ...grpc.CallOption) error {
		switch r := req.(type) {
		case *spannerpb.CreateSessionRequest:
			if r.GetSession().GetMultiplexed() {
				muxCreated.Add(1)
			} else {
				pooledCreated.Add(1)
			}
		case *spannerpb.BatchCreateSessionsRequest:
			pooledCreated.Add(r.SessionCount)
		}
		return invoker(ctx, method, req, reply, cc, opts...)
	}
	client, err := spanner.NewClientWithConfig(ctx, dbName, spanner.ClientConfig{DisableNativeMetrics: true},
		option.WithGRPCDialOption(grpc.WithChainUnaryInterceptor(sessions)))
	check(err)
	defer client.Close()

	step("mutations (Apply)")
	var ms []*spanner.Mutation
	for i := int64(1); i <= 20; i++ {
		ms = append(ms, spanner.InsertMap("Singers", map[string]any{
			"SingerId": i, "Name": fmt.Sprintf("s%02d", i), "Score": float64(i) / 2,
			"Info":   spanner.NullJSON{Value: map[string]any{"i": i}, Valid: true},
			"Fee":    big.NewRat(i*125, 100),
			"Tags":   []string{"a", fmt.Sprint(i)},
			"Length": durationpb.New(time.Duration(i) * time.Second),
			"Kind":   structpb.NullValue_NULL_VALUE,
		}))
	}
	ms = append(ms, spanner.Insert("Counters", []string{"Id", "N"}, []any{1, 0}))
	applied, err := client.Apply(ctx, ms)
	check(err)
	beforeUpdate := applied

	step("read-write transaction: DML and BatchUpdate")
	_, err = client.ReadWriteTransaction(ctx, func(ctx context.Context, tx *spanner.ReadWriteTransaction) error {
		n, err := tx.Update(ctx, spanner.Statement{
			SQL:    "UPDATE Singers SET Name = CONCAT(Name, '-x') WHERE SingerId <= @max",
			Params: map[string]any{"max": 5},
		})
		if err != nil {
			return err
		}
		expect("DML row count", n, int64(5))
		counts, err := tx.BatchUpdate(ctx, []spanner.Statement{
			{SQL: "INSERT INTO Singers (SingerId, Name) VALUES (100, 'hundred')"},
			{SQL: "DELETE FROM Singers WHERE SingerId = @id", Params: map[string]any{"id": 20}},
			{SQL: "UPDATE Singers SET Score = Score + 1 WHERE SingerId BETWEEN 16 AND 99"},
		})
		if err != nil {
			return err
		}
		expect("BatchUpdate counts", counts, []int64{1, 1, 4})
		// Read-your-writes inside the transaction.
		row, err := tx.ReadRow(ctx, "Singers", spanner.Key{100}, []string{"Name"})
		if err != nil {
			return err
		}
		var name string
		check(row.Columns(&name))
		expect("read own write", name, "hundred")
		return nil
	})
	check(err)

	step("reads by key and by index")
	row, err := client.Single().ReadRow(ctx, "Singers", spanner.Key{3}, []string{"Name", "Fee", "Info", "Length", "Kind"})
	check(err)
	var (
		name   string
		fee    big.Rat
		info   spanner.NullJSON
		length durationpb.Duration
		kind   structpb.NullValue
	)
	check(row.Columns(&name, &fee, &info, &length, &kind))
	expect("name", name, "s03-x")
	expect("fee", fee.FloatString(2), "3.75")
	expect("json", info.String(), `{"i":3}`)
	expect("proto", length.AsDuration(), 3*time.Second)
	expect("enum", kind, structpb.NullValue_NULL_VALUE)
	var keys []int64
	iter := client.Single().ReadUsingIndex(ctx, "Singers", "SingersByName",
		spanner.KeyRange{Start: spanner.Key{"s10"}, End: spanner.Key{"s13"}, Kind: spanner.ClosedClosed},
		[]string{"SingerId", "Name"})
	check(iter.Do(func(r *spanner.Row) error {
		var id int64
		var n string
		if err := r.Columns(&id, &n); err != nil {
			return err
		}
		keys = append(keys, id)
		return nil
	}))
	expect("index range", keys, []int64{10, 11, 12, 13})

	step("query parameters of every type")
	date := civil.Date{Year: 2026, Month: 12, Day: 2}
	ts := time.Date(2026, 12, 2, 10, 11, 12, 123456000, time.UTC)
	type pair struct {
		Name  string `spanner:"name"`
		Count int64  `spanner:"count"`
	}
	params := []struct {
		name string
		in   any
		out  any // pointer to decode into
		want any
	}{
		{"bool", true, new(bool), true},
		{"int64", int64(-7), new(int64), int64(-7)},
		{"float64", 1.5, new(float64), 1.5},
		{"float32", float32(2.25), new(float32), float32(2.25)},
		{"string", "héllo", new(string), "héllo"},
		{"bytes", []byte{0, 1, 255}, new([]byte), []byte{0, 1, 255}},
		{"date", date, new(civil.Date), date},
		{"timestamp", ts, new(time.Time), ts},
		{"numeric", *big.NewRat(123456789, 1000), new(big.Rat), *big.NewRat(123456789, 1000)},
		{"json", spanner.NullJSON{Value: map[string]any{"a": []any{1.0, "b"}}, Valid: true}, new(spanner.NullJSON),
			spanner.NullJSON{Value: map[string]any{"a": []any{1.0, "b"}}, Valid: true}},
		{"proto", durationpb.New(90 * time.Second), new(durationpb.Duration), durationpb.New(90 * time.Second)},
		{"enum", structpb.NullValue_NULL_VALUE, new(structpb.NullValue), structpb.NullValue_NULL_VALUE},
		{"null string", spanner.NullString{}, new(spanner.NullString), spanner.NullString{}},
		{"int64 array", []int64{1, 2, 3}, new([]int64), []int64{1, 2, 3}},
		{"string array", []spanner.NullString{{StringVal: "x", Valid: true}, {}}, new([]spanner.NullString),
			[]spanner.NullString{{StringVal: "x", Valid: true}, {}}},
		{"timestamp array", []time.Time{ts}, new([]time.Time), []time.Time{ts}},
		{"numeric array", []big.Rat{*big.NewRat(1, 4)}, new([]big.Rat), []big.Rat{*big.NewRat(1, 4)}},
	}
	for _, p := range params {
		var row *spanner.Row
		it := client.Single().Query(ctx, spanner.Statement{SQL: "SELECT @p", Params: map[string]any{"p": p.in}})
		row, err := it.Next()
		it.Stop()
		if err != nil {
			fail("%s parameter: %v", p.name, err)
		}
		check(row.Column(0, p.out))
		switch out := p.out.(type) {
		case *durationpb.Duration:
			expect(p.name, out.AsDuration(), p.want.(*durationpb.Duration).AsDuration())
		case *big.Rat:
			want := p.want.(big.Rat)
			expect(p.name, out.RatString(), want.RatString())
		case *[]big.Rat:
			expect(p.name, (*out)[0].RatString(), p.want.([]big.Rat)[0].RatString())
		case *spanner.NullJSON:
			expect(p.name, out.String(), p.want.(spanner.NullJSON).String())
		default:
			expect(p.name, reflect.ValueOf(p.out).Elem().Interface(), p.want)
		}
	}
	// A struct parameter: its fields are read in SQL.
	it := client.Single().Query(ctx, spanner.Statement{
		SQL:    "SELECT @s.name, @s.count * 2",
		Params: map[string]any{"s": pair{Name: "pair", Count: 21}},
	})
	r, err := it.Next()
	it.Stop()
	check(err)
	var sName string
	var sCount int64
	check(r.Columns(&sName, &sCount))
	expect("struct parameter", fmt.Sprintf("%s %d", sName, sCount), "pair 42")
	// An array of structs, unnested.
	it = client.Single().Query(ctx, spanner.Statement{
		SQL:    "SELECT SUM(x.count) FROM UNNEST(@a) AS x",
		Params: map[string]any{"a": []pair{{"a", 1}, {"b", 2}}},
	})
	r, err = it.Next()
	it.Stop()
	check(err)
	var sum int64
	check(r.Column(0, &sum))
	expect("array of structs", sum, int64(3))
	// A struct in the result.
	it = client.Single().Query(ctx, spanner.Statement{SQL: "SELECT ARRAY(SELECT AS STRUCT 'q' AS name, 7 AS count)"})
	r, err = it.Next()
	it.Stop()
	check(err)
	var structs []*pair
	check(r.Column(0, &structs))
	expect("struct result", *structs[0], pair{"q", 7})

	step("stale reads")
	var staleName string
	row, err = client.Single().WithTimestampBound(spanner.ReadTimestamp(beforeUpdate)).
		ReadRow(ctx, "Singers", spanner.Key{3}, []string{"Name"})
	check(err)
	check(row.Columns(&staleName))
	expect("read at the Apply's commit timestamp", staleName, "s03")
	row, err = client.Single().WithTimestampBound(spanner.MinReadTimestamp(beforeUpdate)).
		ReadRow(ctx, "Singers", spanner.Key{3}, []string{"Name"})
	check(err)
	check(row.Columns(&staleName))
	expect("min read timestamp", staleName, "s03-x")
	// A multi-use read-only transaction at a past timestamp: a read and a query see the same version.
	ro := client.ReadOnlyTransaction().WithTimestampBound(spanner.ReadTimestamp(beforeUpdate))
	row, err = ro.ReadRow(ctx, "Singers", spanner.Key{3}, []string{"Name"})
	check(err)
	check(row.Columns(&staleName))
	expect("read-only transaction read", staleName, "s03")
	rit := ro.Query(ctx, spanner.Statement{SQL: "SELECT COUNT(*) FROM Singers"})
	r, err = rit.Next()
	rit.Stop()
	ro.Close()
	check(err)
	var before int64
	check(r.Column(0, &before))
	expect("read-only transaction query", before, int64(20))
	_, err = client.Single().WithTimestampBound(spanner.ExactStaleness(time.Millisecond)).
		ReadRow(ctx, "Singers", spanner.Key{3}, []string{"Name"})
	check(err)

	step("partitioned DML")
	n, err := client.PartitionedUpdate(ctx, spanner.Statement{SQL: "UPDATE Singers SET Score = 0 WHERE Score IS NOT NULL"})
	check(err)
	expect("partitioned DML lower bound", n >= 19, true)

	step("BatchWrite")
	var groups []*spanner.MutationGroup
	for i := int64(200); i < 203; i++ {
		groups = append(groups, &spanner.MutationGroup{Mutations: []*spanner.Mutation{
			spanner.Insert("Singers", []string{"SingerId", "Name"}, []any{i, "batch"}),
		}})
	}
	bw := client.BatchWrite(ctx, groups)
	applied2 := 0
	check(bw.Do(func(r *spannerpb.BatchWriteResponse) error {
		if r.Status.GetCode() != int32(codes.OK) {
			return fmt.Errorf("group %v: %v", r.Indexes, r.Status)
		}
		applied2 += len(r.Indexes)
		return nil
	}))
	expect("BatchWrite groups applied", applied2, 3)
	expect("BatchWrite rows", count(ctx, client, "SELECT COUNT(*) FROM Singers WHERE Name = 'batch'"), int64(3))

	step("aborted transaction retry")
	var attempts int32
	_, err = client.ReadWriteTransaction(ctx, func(ctx context.Context, tx *spanner.ReadWriteTransaction) error {
		a := atomic.AddInt32(&attempts, 1)
		row, err := tx.ReadRow(ctx, "Counters", spanner.Key{1}, []string{"N"})
		if err != nil {
			return err
		}
		var v int64
		check(row.Columns(&v))
		if a == 1 {
			// A competing commit to the row this transaction read: its commit must abort and the
			// client must run the function again.
			wctx, wcancel := context.WithTimeout(ctx, 10*time.Second)
			_, werr := client.Apply(wctx, []*spanner.Mutation{spanner.Update("Counters", []string{"Id", "N"}, []any{1, 100})},
				spanner.ApplyAtLeastOnce())
			wcancel()
			if werr != nil {
				fmt.Println("competing write:", werr)
			}
		}
		return tx.BufferWrite([]*spanner.Mutation{spanner.Update("Counters", []string{"Id", "N"}, []any{1, v + 1})})
	})
	check(err)
	fmt.Println("attempts:", attempts)
	expect("transaction retried after ABORTED", attempts >= 2, true)
	expect("counter after retry", count(ctx, client, "SELECT N FROM Counters WHERE Id = 1"), int64(101))

	step("multiplexed sessions")
	expect("multiplexed sessions created by the client", muxCreated.Load(), int32(1))
	expect("regular sessions created by the client", pooledCreated.Load(), int32(0))
	// The generated client does not read SPANNER_EMULATOR_HOST itself (the admin clients do).
	sc, err := sapi.NewClient(ctx,
		option.WithEndpoint(os.Getenv("SPANNER_EMULATOR_HOST")),
		option.WithoutAuthentication(),
		option.WithGRPCDialOption(grpc.WithTransportCredentials(insecure.NewCredentials())))
	check(err)
	defer sc.Close()
	ms2, err := sc.CreateSession(ctx, &spannerpb.CreateSessionRequest{Database: dbName, Session: &spannerpb.Session{Multiplexed: true}})
	check(err)
	expect("CreateSession multiplexed", ms2.Multiplexed, true)

	fmt.Printf("\nGO SMOKE OK (%s, cloud.google.com/go/spanner %s)\n", time.Since(start).Round(time.Millisecond), clientVersion())
}

func count(ctx context.Context, c *spanner.Client, sql string) int64 {
	it := c.Single().Query(ctx, spanner.Statement{SQL: sql})
	defer it.Stop()
	r, err := it.Next()
	check(err)
	var n int64
	check(r.Column(0, &n))
	return n
}

// The descriptors of the proto bundle: google/protobuf/duration.proto and struct.proto.
func protoDescriptors() []byte {
	set := &descriptorpb.FileDescriptorSet{File: []*descriptorpb.FileDescriptorProto{
		protodesc.ToFileDescriptorProto(durationpb.File_google_protobuf_duration_proto),
		protodesc.ToFileDescriptorProto(structpb.File_google_protobuf_struct_proto),
	}}
	b, err := proto.Marshal(set)
	check(err)
	return b
}

func step(s string) { fmt.Printf("\n== %s\n", s) }

func expect(what string, got, want any) {
	if !reflect.DeepEqual(got, want) {
		fail("%s: got %v, want %v", what, got, want)
	}
}

func check(err error) {
	if err != nil {
		fail("%v", err)
	}
}

func fail(format string, args ...any) {
	fmt.Fprintf(os.Stderr, "FAIL: "+format+"\n", args...)
	os.Exit(1)
}

// The Go client's module version, from the build info.
func clientVersion() string {
	if bi, ok := debug.ReadBuildInfo(); ok {
		for _, d := range bi.Deps {
			if d.Path == "cloud.google.com/go/spanner" {
				return d.Version
			}
		}
	}
	return "unknown"
}
