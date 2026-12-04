import java.io.ByteArrayOutputStream;
import java.io.StringReader;
import java.math.BigDecimal;
import java.nio.charset.StandardCharsets;
import java.sql.Array;
import java.sql.CallableStatement;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.Savepoint;
import java.sql.Statement;
import java.sql.Types;
import java.time.Duration;
import java.time.LocalDate;
import java.time.LocalDateTime;
import java.time.LocalTime;
import java.time.OffsetDateTime;
import java.time.ZoneOffset;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.List;
import java.util.Properties;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import org.postgresql.PGConnection;
import org.postgresql.PGNotification;
import org.postgresql.copy.CopyManager;
import org.postgresql.ds.PGSimpleDataSource;
import org.postgresql.geometric.PGpoint;
import org.postgresql.largeobject.LargeObject;
import org.postgresql.largeobject.LargeObjectManager;
import org.postgresql.util.PGInterval;
import org.postgresql.util.PGobject;
import org.postgresql.util.PSQLException;

// The PostgreSQL JDBC driver against a server: CRATONVM_PG_URL is a JDBC URL
// with user and password. Every connection works in its own temporary schema
// or one named after the server process, so runs do not disturb each other.
public class PgMain {
    static String url;

    static void show(ResultSet rs) throws SQLException {
        ResultSetMetaData m = rs.getMetaData();
        StringBuilder b = new StringBuilder();
        for (int i = 1; i <= m.getColumnCount(); i++) {
            b.append(i == 1 ? "" : ", ").append(m.getColumnLabel(i)).append(':').append(m.getColumnTypeName(i));
        }
        System.out.println(b);
        while (rs.next()) {
            b.setLength(0);
            for (int i = 1; i <= m.getColumnCount(); i++) {
                b.append(i == 1 ? "  " : " | ").append(rs.getString(i));
            }
            System.out.println(b);
        }
    }

    static void query(Connection c, String sql, Object... args) throws SQLException {
        try (PreparedStatement p = c.prepareStatement(sql)) {
            for (int i = 0; i < args.length; i++) {
                p.setObject(i + 1, args[i]);
            }
            try (ResultSet rs = p.executeQuery()) {
                show(rs);
            }
        }
    }

    static void fails(Connection c, String sql) throws SQLException {
        try (Statement s = c.createStatement()) {
            s.execute(sql);
            System.out.println("no error: " + sql);
        } catch (PSQLException e) {
            var m = e.getServerErrorMessage();
            System.out.println(e.getSQLState() + " " + e.getMessage().replace('\n', ' ')
                    + (m == null ? "" : " [" + m.getConstraint() + "]"));
        }
    }

    static void tables(Connection c) throws SQLException {
        try (Statement s = c.createStatement()) {
            s.execute("create temp table dept(id serial primary key, name text not null unique)");
            s.execute("create temp table emp(id bigserial primary key, name varchar(40) not null,"
                    + " dept int references dept, pay numeric(10,2) constraint paid check (pay > 0), hired date)");
        }
        try (PreparedStatement p = c.prepareStatement("insert into dept(name) values (?)",
                Statement.RETURN_GENERATED_KEYS)) {
            for (String n : new String[] {"Sales", "Tools", "Empty"}) {
                p.setString(1, n);
                p.executeUpdate();
                try (ResultSet k = p.getGeneratedKeys()) {
                    k.next();
                    System.out.println("key " + k.getInt(1) + " " + k.getString("name"));
                }
            }
        }
        Object[][] rows = {
            {"Ada", 1, "3100.50", "2020-01-15"}, {"Bob", 1, "1500.00", "2021-06-01"},
            {"Céline", 2, "2750.25", "2019-11-30"}, {"日本 😀", null, "900.00", null}};
        try (PreparedStatement p = c.prepareStatement("insert into emp(name, dept, pay, hired) values (?,?,?,?)")) {
            for (Object[] r : rows) {
                p.setString(1, (String) r[0]);
                p.setObject(2, r[1], Types.INTEGER);
                p.setBigDecimal(3, new BigDecimal((String) r[2]));
                p.setObject(4, r[3] == null ? null : LocalDate.parse((String) r[3]), Types.DATE);
                p.addBatch();
            }
            System.out.println("batch " + Arrays.stream(p.executeBatch()).filter(n -> n == 1 || n == Statement.SUCCESS_NO_INFO).count());
        }
        query(c, "select e.name, d.name as dept, pay, hired from emp e left join dept d on d.id = e.dept order by pay desc");
        query(c, "select d.name, count(e.id) n, sum(pay) total, round(avg(pay), 3) mean from dept d"
                + " left join emp e on e.dept = d.id group by d.name order by 1");
        query(c, "select name, rank() over (order by pay) r from emp where pay > ? order by r", new BigDecimal("1000"));
        query(c, "with recursive f(n, v) as (select 1, 1::bigint union all select n + 1, v * (n + 1) from f where n < ?)"
                + " select * from f", 6);
    }

    /** Each value sent and read back, by text first and in binary once the server has the statement prepared. */
    static void values(Connection c) throws Exception {
        try (PreparedStatement p = c.prepareStatement(
                "select ?::int2, ?::int4, ?::int8, ?::float4, ?::float8, ?::numeric, ?::bool, ?::text, ?::bytea,"
                        + " ?::date, ?::time, ?::timestamp, ?::timestamptz, ?::uuid, ?::int4[], ?::text[], ?::jsonb")) {
            for (int round = 0; round < 7; round++) {
                int i = 1;
                p.setShort(i++, (short) -7);
                p.setInt(i++, Integer.MIN_VALUE);
                p.setLong(i++, Long.MAX_VALUE);
                p.setFloat(i++, 1.5f);
                p.setDouble(i++, Math.PI);
                p.setBigDecimal(i++, new BigDecimal("-12345678901234567890.000123"));
                p.setBoolean(i++, true);
                p.setString(i++, "tab\t'quote' \\ ü");
                p.setBytes(i++, new byte[] {0, 1, -1, 127, -128});
                p.setObject(i++, LocalDate.of(2024, 2, 29));
                p.setObject(i++, LocalTime.of(23, 59, 58, 123456000));
                p.setObject(i++, LocalDateTime.of(1999, 12, 31, 1, 2, 3, 4000));
                p.setObject(i++, OffsetDateTime.of(2025, 7, 1, 12, 0, 0, 0, ZoneOffset.ofHours(2)));
                p.setObject(i++, UUID.fromString("01234567-89ab-cdef-0123-456789abcdef"));
                p.setArray(i++, c.createArrayOf("int4", new Object[] {1, null, 3}));
                p.setArray(i++, c.createArrayOf("text", new Object[] {"a,b", "\"q\"", null}));
                PGobject json = new PGobject();
                json.setType("jsonb");
                json.setValue("{\"b\": [1, 2.50], \"a\": null}");
                p.setObject(i++, json);
                try (ResultSet r = p.executeQuery()) {
                    r.next();
                    if (round % 6 != 0) {
                        continue;
                    }
                    System.out.println(r.getShort(1) + " " + r.getInt(2) + " " + r.getLong(3) + " " + r.getFloat(4)
                            + " " + r.getDouble(5) + " " + r.getBigDecimal(6) + " " + r.getBoolean(7));
                    System.out.println(r.getString(8) + " " + Arrays.toString(r.getBytes(9)));
                    System.out.println(r.getObject(10, LocalDate.class) + " " + r.getObject(11, LocalTime.class) + " "
                            + r.getObject(12, LocalDateTime.class) + " " + r.getObject(13, OffsetDateTime.class));
                    System.out.println(r.getDate(10) + " " + r.getTimestamp(12) + " " + r.getObject(14, UUID.class));
                    Array a = r.getArray(15);
                    System.out.println(Arrays.toString((Object[]) a.getArray()) + " "
                            + Arrays.toString((Object[]) r.getArray(16).getArray()) + " " + r.getObject(17)
                            + " " + r.getObject(17).getClass().getName());
                    for (int k = 1; k <= 14; k++) {
                        System.out.print((k == 1 ? "" : " ") + r.getObject(k).getClass().getSimpleName());
                    }
                    System.out.println();
                }
            }
        }
        try (Statement s = c.createStatement();
                ResultSet r = s.executeQuery("select interval '1 year 2 days 03:04:05.5', point '(1.5,-2)', 'x'::\"char\","
                        + " null::int, 'infinity'::timestamp, '12.5'::money::numeric, inet '10.0.0.1/8'")) {
            r.next();
            PGInterval v = (PGInterval) r.getObject(1);
            PGpoint q = (PGpoint) r.getObject(2);
            System.out.println(v + " " + v.getYears() + " " + v.getSeconds() + " " + q + " " + q.x + " " + r.getString(3)
                    + " " + r.getInt(4) + " " + r.wasNull() + " " + r.getString(5) + " " + r.getBigDecimal(6)
                    + " " + r.getString(7));
        }
    }

    static void transactions(Connection c) throws SQLException {
        fails(c, "insert into dept(name) values ('Sales')");
        fails(c, "insert into emp(name, pay) values ('Zed', -1)");
        fails(c, "insert into emp(name, dept) values ('Zed', 99)");
        fails(c, "selec 1");
        fails(c, "select * from nothing");
        fails(c, "select 1 / 0");
        c.setAutoCommit(false);
        try (Statement s = c.createStatement()) {
            s.executeUpdate("update emp set pay = pay * 2");
            Savepoint p = c.setSavepoint("half");
            s.executeUpdate("delete from emp");
            c.rollback(p);
            query(c, "select count(*), sum(pay) from emp");
            fails(c, "select nope");
            fails(c, "select 1");
            c.rollback();
            query(c, "select count(*), sum(pay) from emp");
            // A portal, fetched 100 rows at a time.
            s.setFetchSize(100);
            long sum = 0;
            try (ResultSet r = s.executeQuery("select g from generate_series(1, 10000) g")) {
                while (r.next()) {
                    sum += r.getInt(1);
                }
            }
            System.out.println("cursor " + sum);
            LargeObjectManager lobs = c.unwrap(PGConnection.class).getLargeObjectAPI();
            long oid = lobs.createLO();
            try (LargeObject o = lobs.open(oid, LargeObjectManager.READWRITE)) {
                o.write("large object".getBytes(StandardCharsets.UTF_8));
                o.seek(6);
                System.out.println(new String(o.read(6), StandardCharsets.UTF_8) + " " + o.size64());
            }
            c.rollback();
        }
        c.setAutoCommit(true);
    }

    static void extras(Connection c) throws Exception {
        PGConnection pg = c.unwrap(PGConnection.class);
        CopyManager copy = pg.getCopyAPI();
        try (Statement s = c.createStatement()) {
            s.execute("create temp table pairs(k int, v text)");
            StringBuilder b = new StringBuilder();
            for (int i = 0; i < 20000; i++) {
                b.append(i).append(",\"value ").append(i % 97).append("\"\n");
            }
            System.out.println("copied " + copy.copyIn("copy pairs from stdin (format csv)", new StringReader(b.toString())));
            ByteArrayOutputStream out = new ByteArrayOutputStream();
            copy.copyOut("copy (select v, count(*) from pairs group by v order by 2 desc, 1 limit 3) to stdout", out);
            System.out.print(out.toString(StandardCharsets.UTF_8));
            s.execute("create function pg_temp.twice(x int, out y int, out z text) as"
                    + " $$ begin y := 2 * x; z := 'was ' || x; raise notice 'twice %', x; end $$ language plpgsql");
            try (CallableStatement f = c.prepareCall("{call pg_temp.twice(?, ?, ?)}")) {
                f.setInt(1, 21);
                f.registerOutParameter(2, Types.INTEGER);
                f.registerOutParameter(3, Types.VARCHAR);
                f.execute();
                System.out.println(f.getInt(2) + " " + f.getString(3) + " " + f.getWarnings().getMessage());
            }
            String channel = "c" + pg.getBackendPID();
            s.execute("listen " + channel);
            s.execute("notify " + channel + ", 'hello'");
            for (PGNotification n : pg.getNotifications(5000)) {
                System.out.println("notified " + n.getName().equals(channel) + " " + n.getParameter());
            }
            s.setQueryTimeout(1);
            fails(c, "set statement_timeout = 50; select pg_sleep(5)");
            s.execute("set statement_timeout = 0");
            try {
                s.execute("select pg_sleep(20)");
            } catch (PSQLException e) {
                System.out.println(e.getSQLState() + " " + e.getMessage());
            }
        }
        DatabaseMetaData m = c.getMetaData();
        System.out.println(m.getDatabaseProductName() + " " + m.getDriverName() + " " + m.getDriverVersion() + " "
                + m.getJDBCMajorVersion());
        String own;
        try (Statement s = c.createStatement();
                ResultSet r = s.executeQuery("select pg_my_temp_schema()::regnamespace")) {
            r.next();
            own = r.getString(1);
        }
        try (ResultSet r = m.getColumns(null, own, "emp", "%")) {
            while (r.next()) {
                System.out.print(r.getString("COLUMN_NAME") + ":" + r.getString("TYPE_NAME") + ":"
                        + r.getInt("COLUMN_SIZE") + ":" + r.getString("IS_NULLABLE") + " ");
            }
            System.out.println();
        }
        try (Statement s = c.createStatement(ResultSet.TYPE_SCROLL_INSENSITIVE, ResultSet.CONCUR_UPDATABLE);
                ResultSet r = s.executeQuery("select id, name, pay from emp order by id")) {
            r.last();
            r.updateString("name", "Renamed");
            r.updateRow();
            r.absolute(1);
            System.out.println(r.getString(2) + " " + r.getRow());
        }
        query(c, "select name from emp order by id");
    }

    /** Eight connections at once moving money between accounts under serializable isolation. */
    static void concurrent(ExecutorService pool, Connection c) throws Exception {
        String t = "acc" + c.unwrap(PGConnection.class).getBackendPID();
        try (Statement s = c.createStatement()) {
            s.execute("create table " + t + "(id int primary key, n int not null)");
            s.execute("insert into " + t + " select g, 1000 from generate_series(1, 10) g");
            List<Future<Integer>> all = new ArrayList<>();
            for (int w = 0; w < 8; w++) {
                int seed = w;
                all.add(pool.submit(() -> move(t, seed)));
            }
            int done = 0;
            for (Future<Integer> f : all) {
                done += f.get();
            }
            System.out.println("moves " + done);
            query(c, "select count(*), sum(n) from " + t);
        } finally {
            try (Statement s = c.createStatement()) {
                s.execute("drop table if exists " + t);
            }
        }
    }

    static int move(String t, int seed) throws SQLException {
        int done = 0;
        try (Connection c = DriverManager.getConnection(url)) {
            c.setAutoCommit(false);
            c.setTransactionIsolation(Connection.TRANSACTION_SERIALIZABLE);
            try (PreparedStatement p = c.prepareStatement("update " + t + " set n = n + ? where id = ?")) {
                for (int i = 0; i < 50; ) {
                    try {
                        // The lower row first, so that nobody deadlocks.
                        int a = (seed + i) % 10;
                        int b = (seed * 3 + i * 7 + 1) % 10;
                        p.setInt(1, -seed);
                        p.setInt(2, 1 + Math.min(a, b));
                        p.executeUpdate();
                        p.setInt(1, seed);
                        p.setInt(2, 1 + Math.max(a, b));
                        p.executeUpdate();
                        c.commit();
                        i++;
                        done++;
                    } catch (PSQLException e) {
                        c.rollback();
                        if (!e.getSQLState().startsWith("40")) {
                            throw e;
                        }
                    }
                }
            }
        }
        return done;
    }

    public static void main(String[] args) throws Exception {
        url = System.getenv("CRATONVM_PG_URL");
        try (Connection c = DriverManager.getConnection(url)) {
            tables(c);
            values(c);
            transactions(c);
            extras(c);
            try (ExecutorService pool = Executors.newFixedThreadPool(8)) {
                concurrent(pool, c);
            }
            try (ExecutorService pool = Executors.newVirtualThreadPerTaskExecutor()) {
                concurrent(pool, c);
            }
        }
        try {
            Properties p = new Properties();
            p.setProperty("password", "wrong");
            DriverManager.getConnection(url.replaceAll("&?password=[^&]*", ""), p);
        } catch (PSQLException e) {
            System.out.println(e.getSQLState() + " " + e.getMessage());
        }
        PGSimpleDataSource d = new PGSimpleDataSource();
        d.setUrl(url);
        d.setSslMode("require");
        d.setConnectTimeout((int) Duration.ofSeconds(10).toSeconds());
        try (Connection c = d.getConnection()) {
            query(c, "select ssl, version from pg_stat_ssl where pid = pg_backend_pid()");
            query(c, "select sum(length(repeat('x', g))) from generate_series(1, 3000) g");
        }
    }
}
