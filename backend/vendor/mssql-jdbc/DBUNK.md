# Microsoft JDBC Driver for SQL Server

Only SQL Server profiles that enable Always Encrypted start this driver. The helper runs in a private temporary directory under a local JDK 17 or newer. The normal TDS driver remains independent of Java.

The unmodified [13.6.3.jre11 package](https://repo.maven.apache.org/maven2/com/microsoft/sqlserver/mssql-jdbc/13.6.3.jre11/mssql-jdbc-13.6.3.jre11.jar) is distributed under Microsoft's [MIT license](https://github.com/microsoft/mssql-jdbc/blob/v13.6.3/LICENSE). Its SHA-256 is `68d62bf746aebd53379d85d98dcf52f71c1ea959341f3e649bd15eedd43964a6`.

When updating the package, verify the [published digest](https://repo.maven.apache.org/maven2/com/microsoft/sqlserver/mssql-jdbc/13.6.3.jre11/mssql-jdbc-13.6.3.jre11.jar.sha256) and run `jarsigner -verify`. Update the bridge and fixture pins together. Check alias restrictions, TLS rejection, typed NULLs and refusal to send plaintext parameters before shipping a different driver.

See [Microsoft's Always Encrypted configuration](https://learn.microsoft.com/en-us/sql/connect/jdbc/using-always-encrypted-with-the-jdbc-driver).
