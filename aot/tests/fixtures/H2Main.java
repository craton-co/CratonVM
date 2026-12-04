import java.io.StringReader;
import java.math.BigDecimal;
import java.nio.file.Files;
import java.nio.file.Path;
import java.sql.Blob;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.Date;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.Savepoint;
import java.sql.Statement;
import java.sql.Timestamp;
import java.sql.Types;
import java.time.LocalDate;
import java.util.ArrayList;
import java.util.Comparator;
import java.util.List;
import java.util.Locale;
import java.util.UUID;
import java.util.concurrent.ExecutorService;
import java.util.concurrent.Executors;
import java.util.concurrent.Future;
import java.util.stream.Stream;

/** H2 over JDBC: queries, transactions, types, functions, a file database, concurrent connections. */
public class H2Main {
    static void show(Statement s, String sql) throws SQLException {
        try (ResultSet r = s.executeQuery(sql)) {
            ResultSetMetaData m = r.getMetaData();
            StringBuilder head = new StringBuilder();
            for (int i = 1; i <= m.getColumnCount(); i++) {
                head.append(i > 1 ? ", " : "").append(m.getColumnLabel(i)).append(':').append(m.getColumnTypeName(i));
            }
            System.out.println(head);
            while (r.next()) {
                StringBuilder row = new StringBuilder("  ");
                for (int i = 1; i <= m.getColumnCount(); i++) {
                    row.append(i > 1 ? " | " : "").append(r.getString(i));
                }
                System.out.println(row);
            }
        }
    }

    static void queries(Connection c) throws SQLException {
        try (Statement s = c.createStatement()) {
            s.execute("""
                    create table dept(id int primary key, name varchar(40) not null unique);
                    create table emp(id int generated always as identity primary key, name varchar(40),
                        dept int references dept(id), pay decimal(10, 2), hired date, check (pay >= 0));
                    create index emp_dept on emp(dept, pay desc);
                    create view rich as select name, pay from emp where pay > 2000""");
            s.executeUpdate("insert into dept values (1, 'Sales'), (2, 'Tools'), (3, 'Empty')");
            try (PreparedStatement p = c.prepareStatement("insert into emp(name, dept, pay, hired) values (?, ?, ?, ?)",
                    Statement.RETURN_GENERATED_KEYS)) {
                Object[][] rows = {{"Ada", 1, "3100.50", "2020-01-15"}, {"Bob", 1, "1500", "2021-06-01"},
                    {"Céline", 2, "2750.25", "2019-11-30"}, {"Dan", 2, "900", null}, {"Eve", null, "5000", "2024-02-29"}};
                for (Object[] row : rows) {
                    p.setString(1, (String) row[0]);
                    p.setObject(2, row[1], Types.INTEGER);
                    p.setBigDecimal(3, new BigDecimal((String) row[2]));
                    p.setDate(4, row[3] == null ? null : Date.valueOf((String) row[3]));
                    p.addBatch();
                }
                System.out.println(p.executeBatch().length + " inserted");
                try (ResultSet k = p.getGeneratedKeys()) {
                    k.next();
                    System.out.println("first key " + k.getInt(1));
                }
            }
            show(s, "select e.name, d.name as dept, e.pay from emp e left join dept d on e.dept = d.id order by e.pay desc");
            show(s, "select d.name, count(e.id) n, sum(e.pay) total, avg(e.pay) mean from dept d left join emp e"
                    + " on e.dept = d.id group by d.name having count(e.id) >= 0 order by 1");
            show(s, "select name, rank() over (partition by dept order by pay desc) r, sum(pay) over (order by id) run"
                    + " from emp order by id");
            show(s, "with recursive t(n, f) as (select 1, 1 union all select n + 1, f * (n + 1) from t where n < 6)"
                    + " select * from t");
            show(s, "select upper(name), year(hired), hired + interval '1' month, dayname(hired) from emp"
                    + " where name like '%a%' or name regexp '^C' order by id");
            show(s, "select * from rich union select 'x', 1 order by 2");
            show(s, "select listagg(name, '/') within group (order by name) l, max(hired) m from emp");
            show(s, "explain select * from emp where dept = 1 and pay > 1000");
            System.out.println(s.executeUpdate("merge into dept key(id) values (3, 'Full'), (4, 'New')") + " merged, "
                    + s.executeUpdate("update emp set pay = pay * 1.1 where dept = 2") + " updated, "
                    + s.executeUpdate("delete from emp where pay < 1000") + " deleted");
            for (String bad : new String[] {"insert into emp(name, dept) values ('Z', 99)", "select * from nowhere",
                "insert into dept values (1, 'Again')", "selec 1", "insert into emp(name, pay) values ('N', -1)",
                "select 1 / 0"}) {
                try {
                    s.execute(bad);
                    System.out.println("no error");
                } catch (SQLException e) {
                    System.out.println(e.getSQLState() + " " + e.getErrorCode() + " " + e.getMessage().split("\n")[0]);
                }
            }
        }
    }

    static void types(Connection c) throws Exception {
        try (Statement s = c.createStatement()) {
            s.execute("create table t(b boolean, i tinyint, l bigint, d double precision, f decfloat(20), ts timestamp,"
                    + " tz timestamp with time zone, u uuid, bin varbinary(10), doc clob, big blob, j json, a int array,"
                    + " e enum('low', 'high'))");
            try (PreparedStatement p = c.prepareStatement(
                    "insert into t values (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ? format json, ?, ?)")) {
                p.setBoolean(1, true);
                p.setByte(2, (byte) -7);
                p.setLong(3, Long.MIN_VALUE);
                p.setDouble(4, 1.5e300);
                p.setBigDecimal(5, new BigDecimal("12.340"));
                p.setTimestamp(6, Timestamp.valueOf("2024-02-29 12:34:56.789"));
                p.setObject(7, java.time.OffsetDateTime.parse("2024-03-01T10:00:00+02:00"));
                p.setObject(8, UUID.fromString("01234567-89ab-cdef-0123-456789abcdef"));
                p.setBytes(9, new byte[] {1, -1, 0});
                p.setCharacterStream(10, new StringReader("long text ".repeat(5000)));
                Blob blob = c.createBlob();
                blob.setBytes(1, new byte[100_000]);
                p.setBlob(11, blob);
                p.setString(12, "{\"k\": [1, 2.5, null]}");
                p.setArray(13, c.createArrayOf("INTEGER", new Object[] {3, 1, 2}));
                p.setString(14, "high");
                p.executeUpdate();
            }
            try (ResultSet r = s.executeQuery("select * from t")) {
                r.next();
                System.out.println(r.getBoolean("b") + " " + r.getByte("i") + " " + r.getLong("l") + " " + r.getDouble("d")
                        + " " + r.getBigDecimal("f") + " " + r.getTimestamp("ts") + " " + r.getObject("tz") + " "
                        + r.getObject("u") + " " + r.getBytes("bin").length + " " + r.getClob("doc").length() + " "
                        + r.getBlob("big").length() + " " + r.getString("j") + " " + r.getString("a") + " "
                        + r.getString("e") + " " + r.getObject("ts", java.time.LocalDateTime.class));
            }
            show(s, "select a[2], cardinality(a), j, cast(f as int) from t");
        }
    }

    static void transactions(Connection c) throws SQLException {
        c.setAutoCommit(false);
        try (Statement s = c.createStatement()) {
            s.executeUpdate("insert into dept values (10, 'A')");
            Savepoint p = c.setSavepoint("p");
            s.executeUpdate("insert into dept values (11, 'B')");
            c.rollback(p);
            c.commit();
            s.executeUpdate("delete from emp");
            c.rollback();
            show(s, "select (select count(*) from emp) e, (select count(*) from dept where id >= 10) d");
        }
        c.setAutoCommit(true);
    }

    public static int triple(int x) {
        return 3 * x;
    }

    public static void main(String[] args) throws Exception {
        Locale.setDefault(Locale.US);
        String url = "jdbc:h2:mem:test;DB_CLOSE_DELAY=-1";
        try (Connection c = DriverManager.getConnection(url, "sa", "")) {
            DatabaseMetaData m = c.getMetaData();
            System.out.println(m.getDatabaseProductName() + " " + m.getDatabaseProductVersion() + " " + m.getDriverName());
            queries(c);
            types(c);
            transactions(c);
            try (Statement s = c.createStatement(); ResultSet r = m.getTables(null, "PUBLIC", "%", null)) {
                s.execute("create alias triple for 'H2Main.triple'");
                show(s, "select triple(14)");
                while (r.next()) {
                    System.out.print(r.getString("TABLE_NAME") + " ");
                }
                System.out.println();
            }
        }

        Path dir = Files.createTempDirectory("native-image-h2");
        String file = "jdbc:h2:" + dir.resolve("db").toString().replace('\\', '/');
        try (Connection c = DriverManager.getConnection(file + ";CIPHER=AES", "sa", "filepwd userpwd");
                Statement s = c.createStatement()) {
            s.execute("create table kv(k int primary key, v varchar) as select x, 'value ' || x from system_range(1, 20000)");
            s.execute("create index kv_v on kv(v)");
        }
        try (Connection c = DriverManager.getConnection(file + ";CIPHER=AES", "sa", "filepwd userpwd");
                Statement s = c.createStatement()) {
            show(s, "select count(*) n, min(v) lo, max(k) hi from kv where v > 'value 19'");
            s.execute("script to '" + dir.resolve("dump.sql").toString().replace('\\', '/') + "' table kv");
            System.out.println(Files.readAllLines(dir.resolve("dump.sql")).size() > 100);
        }
        try (Connection c = DriverManager.getConnection(file + ";CIPHER=AES", "sa", "wrong userpwd")) {
            System.out.println("opened");
        } catch (SQLException e) {
            System.out.println(e.getSQLState() + " " + e.getErrorCode());
        }

        try (ExecutorService threads = Executors.newFixedThreadPool(8);
                Connection c = DriverManager.getConnection(url, "sa", ""); Statement s = c.createStatement()) {
            s.execute("create table hits(id int primary key, n int)");
            s.execute("insert into hits select x, 0 from system_range(1, 10)");
            List<Future<Integer>> all = new ArrayList<>();
            for (int t = 0; t < 8; t++) {
                int seed = t;
                all.add(threads.submit(() -> {
                    int done = 0;
                    try (Connection own = DriverManager.getConnection(url, "sa", "");
                            PreparedStatement p = own.prepareStatement("update hits set n = n + 1 where id = ?")) {
                        for (int i = 0; i < 500; i++) {
                            p.setInt(1, 1 + (i + seed) % 10);
                            done += p.executeUpdate();
                        }
                    }
                    return done;
                }));
            }
            int done = 0;
            for (Future<Integer> f : all) {
                done += f.get();
            }
            show(s, "select sum(n) total, min(n) lo, max(n) hi, " + done + " done from hits");
            s.execute("shutdown");
        }
        try (Stream<Path> files = Files.walk(dir)) {
            files.sorted(Comparator.reverseOrder()).forEach(p -> p.toFile().delete());
        }
        System.out.println("closed " + Files.exists(dir) + " " + LocalDate.EPOCH);
    }
}
