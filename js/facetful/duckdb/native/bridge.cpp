// What js/facetful/duckdb/worker.js calls: columns in as raw buffers, one
// read-only query at a time, its result out as raw buffers in the layout of
// facetful's results.
#include "duckdb.hpp"
#include "duckdb/common/vector_operations/vector_operations.hpp"
#include "duckdb/main/appender.hpp"
#include "duckdb/catalog/catalog_entry/table_catalog_entry.hpp"
#include "duckdb/optimizer/optimizer.hpp"
#include "duckdb/planner/operator/logical_get.hpp"
#include "duckdb/planner/planner.hpp"
#include "duckdb/parser/parser.hpp"
#include "duckdb/parser/parsed_expression_iterator.hpp"
#include "duckdb/parser/expression/subquery_expression.hpp"
#include "duckdb/parser/query_node.hpp"
#include "duckdb/parser/statement/copy_statement.hpp"
#include "duckdb/parser/statement/create_statement.hpp"
#include "duckdb/parser/statement/explain_statement.hpp"
#include "duckdb/parser/statement/multi_statement.hpp"
#include "duckdb/parser/statement/select_statement.hpp"
#include "duckdb/parser/tableref/basetableref.hpp"
#include "facetful_scan.hpp"
#include <emscripten.h>
#include <cmath>
#include <cstring>
#include <memory>
#include <string>
#include <vector>
using namespace duckdb;

enum Kind : uint32_t { INT = 1, FLOAT, BOOL, TEXT, DATE, TIMESTAMP };

// One column of an append, as eight u32 words.
struct In {
	uint32_t kind;
	const void *values;       // f64 per row (bool: u8)
	const uint8_t *validity;  // a bit per row, set = a value
	const uint32_t *offsets;  // text: rows + 1, or the dictionary's
	const char *bytes;
	const void *codes; // dictionary text: a code per row
	uint32_t code_width;
	uint32_t dict_len;
};

struct Out {
	std::string name, type;
	uint32_t kind = TEXT;
	uint32_t inexact = 0; // a whole number past 2^53 was rounded
	std::vector<double> values;
	std::vector<uint8_t> bools, validity;
	std::vector<uint32_t> offsets;
	std::string bytes;
};

// Bytes the worker reads for it: Module.fdRead(source, offset, length) gives
// a Uint8Array, at once.
EM_JS(int, facetful_read, (int source, double offset, uint32_t len, void *to), {
	try {
		const b = Module.fdRead(source, offset, len);
		if (b.byteLength !== len) return 1;
		HEAPU8.set(b, to >>> 0);
		return 0;
	} catch (e) {
		return 1;
	}
});
struct PageSource : public facetful::Source {
	int id;
	double size;
	PageSource(int id, double size) : id(id), size(size) {
	}
	idx_t Size() override {
		return (idx_t)size;
	}
	void ReadAt(idx_t offset, idx_t len, data_ptr_t to) override {
		if (facetful_read(id, (double)offset, (uint32_t)len, to)) throw IOException("the table's image could not be read");
	}
};
static case_insensitive_map_t<shared_ptr<facetful::Image>> images;

static std::unique_ptr<DuckDB> db;
static std::unique_ptr<Connection> con;
static std::string text;
static std::vector<Out> result;
static uint32_t result_rows;

static Connection &connection() {
	if (!con) {
		db = std::make_unique<DuckDB>(nullptr);
		con = std::make_unique<Connection>(*db);
		facetful::Register(*con, [](const string &name) {
			auto i = images.find(name);
			return i == images.end() ? nullptr : i->second;
		});
	}
	return *con;
}

template <class F>
static int guarded(F f) {
	try {
		f();
		return 0;
	} catch (std::exception &e) {
		text = ErrorData(e).Message();
	} catch (...) {
		text = "DuckDB failed";
	}
	return 1;
}

static LogicalType column_type(uint32_t kind) {
	switch (kind) {
	case INT: return LogicalType::BIGINT;
	case FLOAT: return LogicalType::DOUBLE;
	case BOOL: return LogicalType::BOOLEAN;
	case DATE: return LogicalType::DATE;
	case TIMESTAMP: return LogicalType::TIMESTAMP;
	default: return LogicalType::VARCHAR;
	}
}

static bool bit(const uint8_t *v, idx_t i) {
	return !v || (v[i >> 3] >> (i & 7) & 1);
}

static void append_column(const In &in, Vector *dict, Vector &out, idx_t from, idx_t n) {
	if (dict) {
		// row codes over one shared dictionary; NULL is its last entry
		SelectionVector sel(n);
		for (idx_t i = 0; i < n; i++) {
			idx_t r = from + i;
			uint32_t c = in.code_width == 4 ? ((const uint32_t *)in.codes)[r] : ((const uint16_t *)in.codes)[r];
			sel.set_index(i, bit(in.validity, r) && c < in.dict_len ? c : in.dict_len);
		}
		out.Dictionary(*dict, in.dict_len + 1, sel, n);
		return;
	}
	auto &valid = FlatVector::Validity(out);
	auto f64 = (const double *)in.values;
	for (idx_t i = 0; i < n; i++) {
		idx_t r = from + i;
		if (!bit(in.validity, r)) {
			valid.SetInvalid(i);
			continue;
		}
		switch (in.kind) {
		case INT: FlatVector::GetData<int64_t>(out)[i] = (int64_t)f64[r]; break;
		case FLOAT: FlatVector::GetData<double>(out)[i] = f64[r]; break;
		case BOOL: FlatVector::GetData<bool>(out)[i] = ((const uint8_t *)in.values)[r] != 0; break;
		case DATE: FlatVector::GetData<date_t>(out)[i] = date_t((int32_t)f64[r]); break;
		case TIMESTAMP: FlatVector::GetData<timestamp_t>(out)[i] = timestamp_t((int64_t)f64[r] * 1000); break;
		default:
			FlatVector::GetData<string_t>(out)[i] =
			    StringVector::AddString(out, in.bytes + in.offsets[r], in.offsets[r + 1] - in.offsets[r]);
		}
	}
}

// How a DuckDB type leaves: the page knows six kinds, the rest is text.
static uint32_t out_kind(const LogicalType &t, LogicalType &as) {
	switch (t.id()) {
	case LogicalTypeId::BOOLEAN: as = LogicalType::BOOLEAN; return BOOL;
	case LogicalTypeId::TINYINT: case LogicalTypeId::SMALLINT: case LogicalTypeId::INTEGER: case LogicalTypeId::BIGINT:
	case LogicalTypeId::UTINYINT: case LogicalTypeId::USMALLINT: case LogicalTypeId::UINTEGER: case LogicalTypeId::UBIGINT:
	case LogicalTypeId::HUGEINT: case LogicalTypeId::UHUGEINT: as = LogicalType::DOUBLE; return INT;
	case LogicalTypeId::FLOAT: case LogicalTypeId::DOUBLE: case LogicalTypeId::DECIMAL: as = LogicalType::DOUBLE; return FLOAT;
	case LogicalTypeId::DATE: as = LogicalType::DATE; return DATE;
	case LogicalTypeId::TIMESTAMP: case LogicalTypeId::TIMESTAMP_TZ: case LogicalTypeId::TIMESTAMP_SEC:
	case LogicalTypeId::TIMESTAMP_MS: case LogicalTypeId::TIMESTAMP_NS: as = LogicalType::TIMESTAMP; return TIMESTAMP;
	default: as = LogicalType::VARCHAR; return TEXT;
	}
}

static int64_t floor_div(int64_t a, int64_t b) {
	return a / b - (a % b < 0);
}

static void read_chunk(DataChunk &chunk, idx_t at) {
	idx_t n = chunk.size();
	for (idx_t c = 0; c < result.size(); c++) {
		auto &out = result[c];
		LogicalType as;
		out_kind(chunk.data[c].GetType(), as);
		Vector v(as, n);
		if (chunk.data[c].GetType() == as) {
			v.Reference(chunk.data[c]);
		} else {
			VectorOperations::Cast(*con->context, chunk.data[c], v, n);
		}
		v.Flatten(n);
		auto &valid = FlatVector::Validity(v);
		out.validity.resize((at + n + 7) / 8);
		for (idx_t i = 0; i < n; i++) {
			bool ok = valid.RowIsValid(i);
			if (ok) out.validity[(at + i) >> 3] |= 1 << ((at + i) & 7);
			switch (out.kind) {
			case BOOL: out.bools.push_back(ok && FlatVector::GetData<bool>(v)[i]); break;
			case DATE: out.values.push_back(ok ? FlatVector::GetData<date_t>(v)[i].days : 0); break;
			case TIMESTAMP: out.values.push_back(ok ? (double)floor_div(FlatVector::GetData<timestamp_t>(v)[i].value, 1000) : 0); break;
			case TEXT: {
				if (ok) {
					auto s = FlatVector::GetData<string_t>(v)[i];
					out.bytes.append(s.GetData(), s.GetSize());
				}
				if (out.bytes.size() > UINT32_MAX / 2) throw InvalidInputException("a text column of this result is past 2 GB");
				out.offsets.push_back((uint32_t)out.bytes.size());
				break;
			}
			default: {
				double x = ok ? FlatVector::GetData<double>(v)[i] : 0;
				if (out.kind == INT && std::fabs(x) >= 9007199254740992.0) out.inexact = 1;
				out.values.push_back(x);
			}
			}
		}
	}
}

static void scans(LogicalOperator &op) {
	if (op.type == LogicalOperatorType::LOGICAL_GET) {
		auto &get = op.Cast<LogicalGet>();
		auto table = get.GetTable();
		if (table && table->schema.name == "shadow") {
			text += table->name + "\t\n"; // read, if only to count its rows
			for (auto &c : get.GetColumnIds()) {
				if (!c.IsVirtualColumn()) text += table->name + "\t" + get.names[c.GetPrimaryIndex()] + "\n";
			}
		}
	}
	for (auto &child : op.children) scans(*child);
}

static void names_in(QueryNode &node, unordered_set<string> &names) {
	std::function<void(unique_ptr<ParsedExpression> &)> expr = [&](unique_ptr<ParsedExpression> &e) {
		if (e->GetExpressionClass() == ExpressionClass::SUBQUERY) names_in(*e->Cast<SubqueryExpression>().subquery->node, names);
		ParsedExpressionIterator::EnumerateChildren(*e, expr);
	};
	ParsedExpressionIterator::EnumerateQueryNodeChildren(node, expr, [&](TableRef &ref) {
		if (ref.type != TableReferenceType::BASE_TABLE) return;
		auto &t = ref.Cast<BaseTableRef>();
		if (t.schema_name.empty() && t.catalog_name.empty()) names.insert(t.table_name);
	});
}

// Throws unless the statement only reads. What an EXPLAIN explains counts, as
// ANALYZE runs it; and a PIVOT is several statements: its enums, then a query
// (or a write, when it is within one).
static void reads_only(SQLStatement &st) {
	switch (st.type) {
	case StatementType::SELECT_STATEMENT:
		return;
	case StatementType::EXPLAIN_STATEMENT:
		return reads_only(*st.Cast<ExplainStatement>().stmt);
	case StatementType::MULTI_STATEMENT:
		for (auto &part : st.Cast<MultiStatement>().statements) {
			if (part->type != StatementType::CREATE_STATEMENT || part->Cast<CreateStatement>().info->type != CatalogType::TYPE_ENTRY) reads_only(*part);
		}
		return;
	default:
		throw InvalidInputException("only queries run here, not %s", StatementTypeToString(st.type));
	}
}

extern "C" {
const char *fd_text() {
	return text.c_str();
}

// The page's own statements (create table, attach).
int fd_exec(const char *sql) {
	return guarded([&] {
		auto r = connection().Query(sql);
		if (r->HasError()) r->ThrowError();
	});
}

// Names of the tables a query reads, one a line, in fd_text().
int fd_tables(const char *sql) {
	return guarded([&] {
		auto &c = connection();
		unordered_set<string> names;
		try {
			names = c.GetTableNames(sql);
		} catch (std::exception &) {
			// it binds the query, and USING (x) needs the table to be there:
			// every name in the parse tree instead (those of CTEs too, which
			// does no harm: at most a column is copied that nothing reads)
			names.clear();
			Parser parser(c.context->GetParserOptions());
			parser.ParseQuery(sql);
			for (auto &st : parser.statements) {
				if (st->type == StatementType::SELECT_STATEMENT) names_in(*st->Cast<SelectStatement>().node, names);
			}
		}
		text.clear();
		for (auto &n : names) text += n + "\n";
	});
}

// The columns a query reads of the tables in schema `shadow`, which are empty
// and have every column: "table<TAB>column" a line, in fd_text(). DuckDB
// binds and prunes as it will when the query runs; only the rules that would
// see the tables are empty are off.
int fd_columns(const char *sql) {
	return guarded([&] {
		auto &c = connection();
		auto statements = c.ExtractStatements(sql);
		if (statements.size() != 1) throw InvalidInputException("not a single statement");
		struct Without { // whatever way it ends
			set<OptimizerType> &disabled;
			~Without() {
				disabled.clear();
			}
		} without {DBConfig::GetConfig(*c.context).options.disabled_optimizers};
		without.disabled = {OptimizerType::STATISTICS_PROPAGATION, OptimizerType::EMPTY_RESULT_PULLUP};
		text.clear();
		c.context->RunFunctionInTransaction([&] {
			Planner planner(*c.context);
			planner.CreatePlan(std::move(statements[0]));
			Optimizer optimizer(*planner.binder, *c.context);
			scans(*optimizer.Optimize(std::move(planner.plan)));
		});
	});
}

int fd_append(const char *table, uint32_t rows, uint32_t ncols, const In *cols) {
	return guarded([&] {
		vector<LogicalType> types;
		vector<unique_ptr<Vector>> dicts;
		for (uint32_t c = 0; c < ncols; c++) {
			auto &in = cols[c];
			types.push_back(column_type(in.kind));
			dicts.push_back(nullptr);
			if (in.codes) {
				auto d = make_uniq<Vector>(LogicalType::VARCHAR, (idx_t)in.dict_len + 1);
				auto s = FlatVector::GetData<string_t>(*d);
				for (uint32_t i = 0; i < in.dict_len; i++) {
					s[i] = StringVector::AddString(*d, in.bytes + in.offsets[i], in.offsets[i + 1] - in.offsets[i]);
				}
				FlatVector::Validity(*d).Resize((idx_t)in.dict_len + 1);
				FlatVector::Validity(*d).SetInvalid(in.dict_len);
				dicts.back() = std::move(d);
			}
		}
		Appender app(connection(), table);
		for (idx_t from = 0; from < rows; from += STANDARD_VECTOR_SIZE) {
			idx_t n = MinValue<idx_t>(STANDARD_VECTOR_SIZE, rows - from);
			DataChunk chunk;
			chunk.Initialize(Allocator::DefaultAllocator(), types);
			for (uint32_t c = 0; c < ncols; c++) append_column(cols[c], dicts[c].get(), chunk.data[c], from, n);
			chunk.SetCardinality(n);
			app.AppendDataChunk(chunk);
		}
		app.Close();
	});
}

// Table `name` is the image the page calls `source`, read where it is.
// `keep`: how many bytes of what it read last stay in memory.
int fd_image(const char *name, int source, double size, double keep) {
	return guarded([&] {
		connection();
		auto image = make_shared_ptr<facetful::Image>(make_uniq<PageSource>(source, size));
		image->budget = (idx_t)keep;
		images[name] = std::move(image);
	});
}
void fd_image_close(const char *name) {
	images.erase(name);
}
double fd_image_read(const char *name) {
	auto i = images.find(name);
	return i == images.end() ? 0 : (double)i->second->bytes_read;
}

void fd_free() {
	result.clear();
	result.shrink_to_fit();
	result_rows = 0;
}

// One statement that only reads: a copy that a query could change would no
// longer be the data facetful holds.
int fd_query(const char *sql) {
	fd_free();
	int failed = guarded([&] {
		auto &c = connection();
		Parser parser(c.context->GetParserOptions());
		parser.ParseQuery(sql);
		if (parser.statements.size() != 1) throw InvalidInputException("one statement at a time");
		reads_only(*parser.statements[0]);
		unique_ptr<QueryResult> r = c.Query(sql);
		if (r->HasError()) r->ThrowError();
		while (r->statement_type != StatementType::SELECT_STATEMENT && r->statement_type != StatementType::EXPLAIN_STATEMENT && r->next) {
			auto next = std::move(r->next);
			r = std::move(next);
			if (r->HasError()) r->ThrowError();
		}
		for (idx_t i = 0; i < r->ColumnCount(); i++) {
			Out o;
			LogicalType as;
			o.name = r->ColumnName(i);
			o.type = r->types[i].ToString();
			o.kind = out_kind(r->types[i], as);
			if (o.kind == TEXT) o.offsets.push_back(0);
			result.push_back(std::move(o));
		}
		while (auto chunk = r->Fetch()) {
			if (!chunk->size()) break;
			read_chunk(*chunk, result_rows);
			result_rows += (uint32_t)chunk->size();
		}
	});
	if (failed) fd_free();
	return failed;
}

// The rows of one SELECT as JSON in the file `path`: an array of objects, or
// an object a line.
int fd_export_json(const char *sql, const char *path, int array) {
	return guarded([&] {
		auto &c = connection();
		Parser parser(c.context->GetParserOptions());
		parser.ParseQuery(sql);
		if (parser.statements.size() != 1 || parser.statements[0]->type != StatementType::SELECT_STATEMENT) {
			throw InvalidInputException("an export takes one SELECT (a PIVOT whose columns DuckDB has to look up is more than one: create a table from it first)");
		}
		auto copy = make_uniq<CopyStatement>();
		auto &info = *copy->info;
		info.is_from = false;
		info.file_path = path;
		info.format = "json";
		info.is_format_auto_detected = false;
		info.options["array"] = {Value::BOOLEAN(array != 0)};
		info.select_statement = std::move(parser.statements[0]->Cast<SelectStatement>().node);
		auto r = c.Query(std::move(copy));
		if (r->HasError()) r->ThrowError();
	});
}

uint32_t fd_rows() { return result_rows; }
uint32_t fd_cols() { return (uint32_t)result.size(); }
const char *fd_col_name(uint32_t c) { return result[c].name.c_str(); }
const char *fd_col_type(uint32_t c) { return result[c].type.c_str(); }
uint32_t fd_col_kind(uint32_t c) { return result[c].kind; }
uint32_t fd_col_inexact(uint32_t c) { return result[c].inexact; }
const void *fd_col_values(uint32_t c) { return result[c].kind == BOOL ? (const void *)result[c].bools.data() : (const void *)result[c].values.data(); }
const uint8_t *fd_col_validity(uint32_t c) { return result[c].validity.data(); }
const uint32_t *fd_col_offsets(uint32_t c) { return result[c].offsets.data(); }
const char *fd_col_bytes(uint32_t c) { return result[c].bytes.data(); }
uint32_t fd_col_bytes_len(uint32_t c) { return (uint32_t)result[c].bytes.size(); }
}
