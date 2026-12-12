// Java 17 source-file helper. One private stdin/stdout pair, one verified
// JDBC connection, no shell, interactive prompts, SQL or credential logging.
import com.microsoft.sqlserver.jdbc.SQLServerDriver;
import com.microsoft.sqlserver.jdbc.SQLServerColumnEncryptionKeyStoreProvider;
import java.io.*;
import java.math.BigDecimal;
import java.time.*;
import java.net.*;
import java.nio.ByteBuffer;
import java.nio.charset.StandardCharsets;
import java.nio.file.*;
import java.security.KeyStore;
import java.security.SecureRandom;
import java.security.cert.CertificateFactory;
import java.security.interfaces.RSAPrivateKey;
import java.sql.*;
import java.util.*;
import java.util.concurrent.atomic.AtomicBoolean;
import java.util.logging.LogManager;
import javax.net.SocketFactory;
import javax.net.ssl.SSLContext;
import org.ietf.jgss.GSSCredential;
import org.ietf.jgss.GSSManager;
import org.ietf.jgss.Oid;

public final class AlwaysEncrypted {
    private static final int MAX = 16 * 1024 * 1024;
    private static final String JDBC = "com.microsoft.sqlserver.jdbc.SQLServer";
    private static final DataInputStream in = new DataInputStream(new BufferedInputStream(System.in));
    private static final DataOutputStream out = new DataOutputStream(
        new BufferedOutputStream(new FileOutputStream(FileDescriptor.out), 64 * 1024));
    private static String failure = "PROTOCOL";

    // The driver's internal login loop can follow routing tokens or retry
    // handshakes independently of connectRetryCount. Permit a single dial.
    public static final class SingleSocket extends SocketFactory {
        private static final AtomicBoolean opened = new AtomicBoolean();
        public Socket createSocket() throws IOException {
            if (!opened.compareAndSet(false, true)) throw new IOException();
            return new Socket(Proxy.NO_PROXY);
        }
        public Socket createSocket(String h, int p) throws IOException { throw new IOException(); }
        public Socket createSocket(InetAddress h, int p) throws IOException { throw new IOException(); }
        public Socket createSocket(String h, int p, InetAddress l, int n) throws IOException { throw new IOException(); }
        public Socket createSocket(InetAddress h, int p, InetAddress l, int n) throws IOException { throw new IOException(); }
    }

    // The Java source launcher loads the helper below the application loader.
    // JDBC resolves socketFactoryClass via its own loader. Share the provider
    // interface in vault mode so our provider and JDBC have the same class.
    private static final class DriverLoader extends URLClassLoader {
        private boolean vault;
        DriverLoader() {
            super(new URL[] { SQLServerDriver.class.getProtectionDomain().getCodeSource().getLocation() },
                  ClassLoader.getPlatformClassLoader());
        }
        @Override protected Class<?> loadClass(String name, boolean resolve) throws ClassNotFoundException {
            if (name.equals(SingleSocket.class.getName())) return SingleSocket.class;
            if (vault && name.equals(SQLServerColumnEncryptionKeyStoreProvider.class.getName()))
                return SQLServerColumnEncryptionKeyStoreProvider.class;
            return super.loadClass(name, resolve);
        }
    }

    private static void check(boolean ok) throws IOException {
        if (!ok) throw new IOException();
    }

    private static String input(int size, int limit) throws IOException {
        check(size >= 0 && size <= limit);
        byte[] bytes = new byte[size];
        in.readFully(bytes);
        try {
            return StandardCharsets.UTF_8.newDecoder().decode(ByteBuffer.wrap(bytes)).toString();
        } finally {
            Arrays.fill(bytes, (byte) 0);
        }
    }

    private static String field(int limit) throws IOException {
        return input(in.readInt(), limit);
    }

    private static void output(byte[] bytes) throws IOException {
        if (bytes == null) {
            out.writeInt(-1);
        } else {
            out.writeInt(bytes.length);
            out.write(bytes);
        }
    }

    private static Properties settings(String host, int port, String database, String user,
                                       String credential, String name, String strict, String app,
                                       String intent, String method) throws IOException {
        failure = "CONFIG";
        check(!host.isBlank() && host.indexOf('\\') < 0 && host.indexOf(';') < 0);
        check(port > 0 && port <= 65535);
        check(!name.isBlank() && !name.contains("*") && !name.contains("\\"));
        check(strict.equals("1") || strict.equals("0"));
        check(intent.equals("ReadOnly") || intent.equals("ReadWrite"));
        // JDBC registers the Windows certificate provider outside the
        // per-connection registry. Only run where this cannot occur.
        check(!System.getProperty("os.name").toLowerCase(Locale.ROOT).startsWith("windows"));
        Properties p = new Properties();
        p.setProperty("serverName", host);
        p.setProperty("portNumber", Integer.toString(port));
        if (!database.isEmpty()) p.setProperty("databaseName", database);
        if (method.equals("token")) {
            // JDBC accessToken is a properties-only grant. Never combine it
            // with a SQL login or ask JDBC to select a credential provider.
            check(user.isEmpty() && !credential.isEmpty()
                    && credential.chars().allMatch(c -> c >= 33 && c <= 126));
            p.setProperty("accessToken", credential);
        } else if (method.equals("gss")) {
            check(user.isEmpty() && credential.isEmpty());
            check(System.getProperty("os.name").startsWith("Mac")
                    && Boolean.getBoolean("sun.security.jgss.native")
                    && "/System/Library/Frameworks/GSS.framework/GSS".equals(
                            System.getProperty("sun.security.jgss.lib")));
            check(name.length() <= 128 && name.contains(".")
                    && name.matches("[a-zA-Z0-9.-]+") && !name.contains(".."));
            p.setProperty("integratedSecurity", "true");
            p.setProperty("authenticationScheme", "JavaKerberos");
            // The authenticated TLS name is also the Kerberos target. Do not
            // let reverse DNS or a server-provided redirect select a principal.
            p.setProperty("serverSpn", "MSSQLSvc/" + name + ":" + port);
        } else {
            check(method.equals("sql") && !user.isBlank());
            p.setProperty("user", user);
            p.setProperty("password", credential);
        }
        p.setProperty("applicationName", app.isEmpty() ? "dbunk" : app);
        p.setProperty("applicationIntent", intent);
        p.setProperty("encrypt", strict.equals("1") ? "strict" : "true");
        p.setProperty("sslProtocol", "TLS");
        p.setProperty("trustServerCertificate", "false");
        p.setProperty("hostNameInCertificate", name);
        p.setProperty("columnEncryptionSetting", "Enabled");
        p.setProperty("socketFactoryClass", SingleSocket.class.getName());
        p.setProperty("TransparentNetworkIPResolution", "false");
        p.setProperty("multiSubnetFailover", "false");
        p.setProperty("connectRetryCount", "0");
        p.setProperty("disableStatementPooling", "true");
        p.setProperty("loginTimeout", "10");
        p.setProperty("responseBuffering", "adaptive");
        p.setProperty("maxResultBuffer", "33554432");
        // Explicit setNString still sends Unicode. setString must stay
        // VARCHAR for the driver's exact encrypted column type matching.
        p.setProperty("sendStringParametersAsUnicode", "false");
        p.setProperty("sendTimeAsDatetime", "false");
        return p;
    }

    // A custom trust store replaces the JVM roots. Only public certificates
    // are written, in the private snapshot directory, and only during login.
    private static Path trustStore(Properties p, Path snapshot) throws Exception {
        failure = "TLS";
        check(Files.isRegularFile(snapshot, LinkOption.NOFOLLOW_LINKS)
                && Files.size(snapshot) <= 1024 * 1024);
        KeyStore trust = KeyStore.getInstance("JKS");
        trust.load(null, null);
        try (InputStream ca = Files.newInputStream(snapshot, LinkOption.NOFOLLOW_LINKS)) {
            var certs = CertificateFactory.getInstance("X.509").generateCertificates(ca);
            check(!certs.isEmpty());
            int n = 0;
            for (var cert : certs) trust.setCertificateEntry("root" + n++, cert);
        }
        Path file = Files.createTempFile(snapshot.getParent(), "jdbc-roots-", ".jks");
        byte[] random = new byte[32];
        new SecureRandom().nextBytes(random);
        String password = Base64.getEncoder().encodeToString(random);
        try (OutputStream target = Files.newOutputStream(file, StandardOpenOption.WRITE,
                                                        LinkOption.NOFOLLOW_LINKS)) {
            trust.store(target, password.toCharArray());
        }
        p.setProperty("trustStore", file.toString());
        p.setProperty("trustStoreType", "JKS");
        p.setProperty("trustStorePassword", password);
        return file;
    }

    // The helper has no cloud credentials and never opens a vault URL. The
    // only provider requests are signed key envelopes and enclave signatures.
    // They are sent between complete result frames on the private pipes.
    public static final class VaultProvider extends SQLServerColumnEncryptionKeyStoreProvider {
        private final String key;
        private final boolean enclave;
        VaultProvider(String key, boolean enclave) {
            this.key = key;
            this.enclave = enclave;
        }
        @Override public String getName() { return "AZURE_KEY_VAULT"; }
        @Override public void setName(String name) {
            if (!getName().equals(name)) throw new IllegalArgumentException();
        }
        private synchronized byte[] request(int op, byte[] data, int size) {
            String previous = failure;
            failure = "VAULT";
            try {
                check(data != null && data.length > 0 && data.length <= 4096);
                out.writeByte('V');
                out.writeByte(op);
                output(data);
                out.flush();
                check(in.readInt() == size);
                byte[] reply = new byte[size];
                in.readFully(reply);
                failure = previous;
                return reply;
            } catch (IOException denied) {
                throw new IllegalStateException();
            }
        }
        @Override public byte[] decryptColumnEncryptionKey(String path, String algorithm,
                                                            byte[] encrypted) {
            if (!key.equals(path) || !("RSA_OAEP".equalsIgnoreCase(algorithm)
                    || "RSA-OAEP".equalsIgnoreCase(algorithm))) {
                failure = "VAULT";
                throw new IllegalArgumentException();
            }
            return request('U', encrypted, 32);
        }
        @Override public boolean verifyColumnMasterKeyMetadata(String path, boolean allowed,
                                                                 byte[] signature) {
            return enclave && allowed && key.equals(path) && request('M', signature, 1)[0] == 1;
        }
        @Override public byte[] encryptColumnEncryptionKey(String path, String algorithm, byte[] key) {
            // Provisioning a new column encryption key is an administrative
            // operation, never required for an encrypted parameter.
            throw new UnsupportedOperationException();
        }
    }

    private static void configureEnclave(Properties props, String hgs) throws Exception {
        if (hgs.isEmpty()) return;
        failure = "ENCLAVE";
        URI target = new URI(hgs);
        check("https".equals(target.getScheme()) && target.getHost() != null
                && target.getRawUserInfo() == null && target.getRawQuery() == null
                && target.getRawFragment() == null
                && "/Attestation".equalsIgnoreCase(target.getRawPath()));
        // JDBC obtains the signing certificates from this HGS base URL.
        // The JVM trusts its own HTTPS roots, never the SQL Server CA file.
        HttpURLConnection.setFollowRedirects(false);
        props.setProperty("enclaveAttestationProtocol", "HGS");
        props.setProperty("enclaveAttestationUrl", hgs);
    }

    private static Connection connect(DriverLoader loader) throws Exception {
        String host = field(1024);
        int port = Integer.parseInt(field(5));
        String database = field(1024), user = field(1024), credential = field(65536);
        String name = field(1024), ca = field(65536), store = field(65536);
        char[] secret = field(65536).toCharArray();
        String alias = field(4096), strict = field(1), app = field(1024), intent = field(16);
        String hgs = field(512), method = field(5);
        String workstation = field(384), packet = field(5), login = field(3);
        Properties props = settings(host, port, database, user, credential,
                                    name.isEmpty() ? host : name, strict, app, intent, method);
        Path roots = null;
        GSSCredential ticket = null;
        try {
            String protocols = System.getProperty("jdk.tls.client.protocols");
            if (protocols != null) {
                // The pinned JDBC driver uses SSLContext.getInstance("TLS").
                // Refuse a provider that ignores the isolated JVM's limit.
                failure = "TLS";
                Set<String> allowed = Set.of(protocols.split(","));
                SSLContext context = SSLContext.getInstance("TLS");
                context.init(null, null, null);
                String[] enabled = context.getDefaultSSLParameters().getProtocols();
                check(enabled.length > 0 && allowed.containsAll(Arrays.asList(enabled)));
                failure = "CONFIG";
            }
            if (!workstation.isEmpty()) {
                check(!workstation.isBlank() && workstation.length() <= 128
                    && workstation.chars().noneMatch(Character::isISOControl));
                props.setProperty("workstationID", workstation);
            }
            if (!packet.isEmpty()) {
                int size = Integer.parseInt(packet);
                check(size >= 512 && size <= 16383);
                props.setProperty("packetSize", packet);
            }
            if (!login.isEmpty()) {
                int seconds = Integer.parseInt(login);
                check(seconds > 0 && seconds <= 120);
                props.setProperty("loginTimeout", login);
            }
            configureEnclave(props, hgs);
            loader.vault = store.equals("AZURE_KEY_VAULT");
            Object provider;
            String providerName;
            if (loader.vault) {
                failure = "VAULT";
                check(secret.length == 0 && alias.startsWith("https://")
                        && alias.contains(".vault.azure.net/keys/"));
                provider = new VaultProvider(alias, !hgs.isEmpty());
                providerName = "AZURE_KEY_VAULT";
            } else {
                failure = "KEYSTORE";
                check(alias.matches("[a-zA-Z0-9._-]{1,128}") && secret.length > 0);
                Path path = Path.of(store).toAbsolutePath();
                check(Files.isRegularFile(path, LinkOption.NOFOLLOW_LINKS));
                KeyStore keys = KeyStore.getInstance(store.endsWith(".p12") ? "PKCS12" : "JKS");
                try (InputStream stream = Files.newInputStream(path, LinkOption.NOFOLLOW_LINKS)) {
                    keys.load(stream, secret);
                }
                check(keys.getKey(alias, secret) instanceof RSAPrivateKey && keys.getCertificate(alias) != null);
                provider = loader.loadClass(JDBC + "ColumnEncryptionJavaKeyStoreProvider")
                    .getConstructor(String.class, char[].class).newInstance(path.toString(), secret);
                providerName = "MSSQL_JAVA_KEYSTORE";
            }
            if (!ca.isEmpty()) roots = trustStore(props, Path.of(ca).toAbsolutePath());

            failure = "DRIVER";
            Class<?> api = loader.loadClass(JDBC + "Connection");
            // JDBC 13.6.3 keys its allowlist by serverName:portNumber when
            // portNumber was supplied. Never accept a server-chosen alias.
            api.getMethod("setColumnEncryptionTrustedMasterKeyPaths", Map.class)
                .invoke(null, Map.of(host + ":" + port, List.of(alias)));
            Driver driver = (Driver) loader.loadClass(JDBC + "Driver").getConstructor().newInstance();
            failure = "LOGIN";
            if (method.equals("gss")) {
                failure = "KERBEROS";
                // Driver 13.6.3 only honors useDefaultGSSCredential on
                // Windows. An explicit initiator credential selects the
                // nondelegating, mutually authenticated GSS path on macOS.
                Oid kerberos = new Oid("1.2.840.113554.1.2.2");
                ticket = GSSManager.getInstance().createCredential(null,
                        GSSCredential.DEFAULT_LIFETIME, kerberos, GSSCredential.INITIATE_ONLY);
                check(ticket != null && ticket.getRemainingInitLifetime(kerberos) > 0);
                props.put("gsscredential", ticket);
            }
            Connection db = driver.connect("jdbc:sqlserver://", props);
            check(db != null && SingleSocket.opened.get());
            failure = "DRIVER";
            // Register exactly one provider. No fallback to global providers.
            api.getMethod("registerColumnEncryptionKeyStoreProvidersOnConnection", Map.class)
                .invoke(db, Map.of(providerName, provider));
            return db;
        } finally {
            Arrays.fill(secret, '\0');
            props.clear();
            try {
                if (ticket != null) ticket.dispose();
            } finally {
                if (roots != null) Files.deleteIfExists(roots);
            }
        }
    }

    private static void bind(Class<?> api, PreparedStatement stmt, int index, String type,
                             String value) throws Exception {
        failure = "PARAMETER";
        // In driver 13.6.3 setObject(..., null, ..., true) drops forceEncrypt.
        // Do not fall back to setNull for types with only primitive setters.
        String method;
        Class<?> argument;
        Object data;
        if (type.startsWith("decimal(") || type.startsWith("numeric(")) {
            int comma = type.indexOf(',');
            int precision = Integer.parseInt(type.substring(8, comma));
            int scale = Integer.parseInt(type.substring(comma + 1, type.length() - 1));
            check(precision >= 1 && precision <= 38 && scale >= 0 && scale <= precision);
            BigDecimal exact = new BigDecimal(value).setScale(scale, java.math.RoundingMode.UNNECESSARY);
            check(exact.precision() <= precision && exact.unscaledValue().abs().bitLength() <= 119);
            api.getMethod("setBigDecimal", int.class, BigDecimal.class, int.class, int.class, boolean.class)
                .invoke(stmt, index, exact, precision, scale, true);
            return;
        }
        if (type.startsWith("time(")) {
            int scale = Integer.parseInt(type.substring(5, type.length()-1));
            check(scale >= 0 && scale <= 7);
            // JDBC 13.6.3 only accepts java.sql.Time here. Preserve its
            // millisecond component instead of truncating via Time.valueOf.
            LocalTime wall = LocalTime.parse(value);
            check(wall.getNano() % 1_000_000 == 0);
            api.getMethod("setTime", int.class, Time.class, int.class, boolean.class)
                .invoke(stmt, index, new Time(wall.toNanoOfDay() / 1_000_000), scale, true);
            return;
        }
        if (type.startsWith("datetime2(") || type.startsWith("datetimeoffset(")) {
            int scale = Integer.parseInt(type.substring(type.indexOf('(')+1, type.length()-1));
            check(scale >= 0 && scale <= 7);
            if (type.startsWith("datetime2(")) {
                LocalDateTime local = LocalDateTime.parse(value);
                Timestamp timestamp = Timestamp.valueOf(local);
                check(timestamp.toLocalDateTime().equals(local));
                method = "setTimestamp"; argument = Timestamp.class; data = timestamp;
            } else {
                method = "setDateTimeOffset";
                argument = api.getClassLoader().loadClass("microsoft.sql.DateTimeOffset");
                data = argument.getMethod("valueOf", OffsetDateTime.class)
                    .invoke(null, OffsetDateTime.parse(value));
            }
            api.getMethod(method, int.class, argument, int.class, boolean.class)
                .invoke(stmt, index, data, scale, true);
            return;
        }
        switch (type) {
            case "datetime", "smalldatetime" -> {
                method = type.equals("datetime") ? "setDateTime" : "setSmallDateTime";
                argument = Timestamp.class; data = Timestamp.valueOf(LocalDateTime.parse(value));
            }
            case "money", "smallmoney" -> {
                method = type.equals("money") ? "setMoney" : "setSmallMoney";
                argument = BigDecimal.class; data = new BigDecimal(value);
            }
            case "date" -> {
                LocalDate day = LocalDate.parse(value);
                java.sql.Date date = java.sql.Date.valueOf(day);
                check(date.toLocalDate().equals(day));
                api.getMethod("setDate", int.class, java.sql.Date.class, Calendar.class, boolean.class)
                    .invoke(stmt, index, date, Calendar.getInstance(), true);
                return;
            }
            case "tinyint" -> {
                int number = Integer.parseInt(value);
                check(number >= 0 && number <= 255);
                method = "setByte"; argument = byte.class; data = (byte) number;
            }
            case "smallint" -> {
                method = "setShort"; argument = short.class; data = Short.valueOf(value);
            }
            case "real" -> {
                method = "setFloat"; argument = float.class; data = Float.valueOf(value);
            }
            case "float" -> {
                method = "setDouble"; argument = double.class; data = Double.valueOf(value);
            }
            case "int" -> {
                method = "setInt"; argument = int.class; data = Integer.valueOf(value);
            }
            case "bigint" -> {
                method = "setLong"; argument = long.class; data = Long.valueOf(value);
            }
            case "bit" -> {
                check("1".equals(value) || "0".equals(value) ||
                      "true".equalsIgnoreCase(value) || "false".equalsIgnoreCase(value));
                method = "setBoolean"; argument = boolean.class;
                data = "1".equals(value) || Boolean.parseBoolean(value);
            }
            case "uniqueidentifier" -> {
                if (value != null) check(UUID.fromString(value).toString().equalsIgnoreCase(value));
                method = "setUniqueIdentifier"; argument = String.class; data = value;
            }
            case "nvarchar", "varchar" -> {
                method = type.equals("nvarchar") ? "setNString" : "setString";
                argument = String.class; data = value;
            }
            case "varbinary" -> {
                method = "setBytes"; argument = byte[].class;
                data = value == null ? null : HexFormat.of().parseHex(value,
                        value.regionMatches(true, 0, "0x", 0, 2) ? 2 : 0, value.length());
            }
            default -> throw new IOException();
        }
        api.getMethod(method, int.class, argument, boolean.class).invoke(stmt, index, data, true);
    }

    private static byte[] encode(String value, int available) throws IOException {
        if (value == null) return null;
        failure = "LIMIT";
        // Count exactly before UTF-8 expansion. Reject unpaired UTF-16
        // surrogates rather than replacing them with a different value.
        check(value.length() <= available);
        int used = 0;
        for (int pos = 0; pos < value.length();) {
            int cp = value.codePointAt(pos);
            check(cp < 0xd800 || cp > 0xdfff);
            used += cp < 0x80 ? 1 : cp < 0x800 ? 2 : cp < 0x10000 ? 3 : 4;
            check(used <= available);
            pos += Character.charCount(cp);
        }
        byte[] bytes = value.getBytes(StandardCharsets.UTF_8);
        check(bytes.length == used);
        return bytes;
    }

    private static void rows(ResultSet result) throws Exception {
        ResultSetMetaData meta = result.getMetaData();
        int width = meta.getColumnCount();
        failure = "LIMIT";
        check(width >= 1 && width <= 4096);
        boolean[] binary = new boolean[width];
        byte[][] header = new byte[width * 2][];
        int budget = MAX - 8 * width;
        for (int i = 0; i < width; i++) {
            binary[i] = switch (meta.getColumnType(i+1)) {
                case Types.BINARY, Types.VARBINARY, Types.LONGVARBINARY, Types.BLOB -> true;
                default -> false;
            };
            header[2*i] = encode(meta.getColumnLabel(i+1), budget);
            budget -= header[2*i].length;
            header[2*i+1] = encode(meta.getColumnTypeName(i+1), budget);
            budget -= header[2*i+1].length;
        }
        out.writeByte('H');
        out.writeInt(width);
        for (byte[] bytes : header) output(bytes);
        failure = "QUERY";
        // The Microsoft driver authenticates and decrypts an entire AE
        // cell. Stream getters are unsupported for encrypted values. Retain
        // one bounded row so failures never interrupt an R frame.
        while (result.next()) {
            byte[][] row = new byte[width][];
            budget = MAX - 4 * width;
            for (int i = 0; i < width; i++) {
                failure = "QUERY";
                if (binary[i]) {
                    byte[] value = result.getBytes(i+1);
                    if (value != null) {
                        failure = "LIMIT";
                        check(2L + 2L * value.length <= budget);
                        row[i] = ("0x" + HexFormat.of().formatHex(value)).getBytes(StandardCharsets.US_ASCII);
                    }
                } else {
                    row[i] = encode(result.getString(i+1), budget);
                }
                if (row[i] != null) budget -= row[i].length;
            }
            failure = "QUERY";
            out.writeByte('R');
            for (byte[] bytes : row) output(bytes);
        }
    }

    private static void execute(Connection db, DriverLoader loader, String sql) throws Exception {
        failure = "PROTOCOL";
        int count = in.readInt();
        check(count >= 0 && count <= 256);
        // Consume the complete command before any JDBC call can request a
        // key. A key response shares this input pipe with command fields.
        String[] types = new String[count], values = new String[count];
        int remaining = 1024 * 1024;
        for (int i = 0; i < count; i++) {
            types[i] = field(32);
            int n = in.readInt();
            values[i] = n == -1 ? null : input(n, remaining);
            if (n != -1) remaining -= n;
        }
        failure = "QUERY";
        try (Statement stmt = count == 0 ? db.createStatement() : db.prepareStatement(sql)) {
            boolean result;
            if (count == 0) {
                result = stmt.execute(sql);
            } else {
                Class<?> api = loader.loadClass(JDBC + "PreparedStatement");
                PreparedStatement prepared = (PreparedStatement) stmt;
                for (int i = 0; i < count; i++) {
                    bind(api, prepared, i + 1, types[i], values[i]);
                }
                failure = "QUERY";
                result = prepared.execute();
            }
            int sets = 0;
            for (;;) {
                if (result) {
                    failure = "LIMIT";
                    check(++sets <= 64);
                    failure = "QUERY";
                    try (ResultSet rs = stmt.getResultSet()) {
                        rows(rs);
                    }
                } else if (stmt.getLargeUpdateCount() == -1) {
                    break;
                }
                result = stmt.getMoreResults(Statement.CLOSE_CURRENT_RESULT);
            }
        }
        out.writeByte('D');
        out.flush();
    }

    public static void main(String[] args) {
        try {
            LogManager.getLogManager().reset();
            Locale.setDefault(Locale.ROOT);
            // Bind wall times without applying the desktop's DST rules.
            TimeZone.setDefault(TimeZone.getTimeZone("UTC"));
            try (DriverLoader loader = new DriverLoader(); Connection db = connect(loader)) {
                out.writeByte('K');
                out.flush();
                for (;;) {
                    failure = "PROTOCOL";
                    int first = in.read();
                    if (first == -1) break;
                    int size = (first << 24) | (in.readUnsignedByte() << 16)
                             | (in.readUnsignedByte() << 8) | in.readUnsignedByte();
                    execute(db, loader, input(size, MAX));
                }
            }
        } catch (Throwable error) {
            try {
                out.writeByte('E');
                output((error instanceof OutOfMemoryError ? "LIMIT" : failure)
                    .getBytes(StandardCharsets.US_ASCII));
                out.flush();
            } catch (Throwable ignored) {
                // The parent closes both pipes when a request is cancelled.
            }
            System.exit(1);
        }
    }
}
