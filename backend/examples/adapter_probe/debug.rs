//! Disposable, two-backend PL/pgSQL debug session.
use dbunk_lib::backend::pg_debug::DebugCommand::*;
use tokio_postgres::{Client, NoTls};

pub(super) async fn dial(port: u16, password: &str) -> Result<Client, String> {
    let (client, connection) = tokio_postgres::Config::new()
        .host("127.0.0.1")
        .port(port)
        .user("dbunk")
        .password(password)
        .dbname("postgres")
        .options("-c statement_timeout=15000")
        .connect(NoTls)
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    Ok(client)
}

async fn search_path(client: &Client) -> Result<String, String> {
    client
        .query_one("SHOW search_path", &[])
        .await
        .map(|row| row.get(0))
        .map_err(|e| e.to_string())
}

pub async fn run(port: u16, password: &str) -> Result<(), String> {
    let target = dial(port, password).await?;
    let client = dial(port, password).await?;
    let err = |e: tokio_postgres::Error| format!("{e:?}");
    let relocatable:bool=client.query_one("SELECT v.relocatable FROM pg_catalog.pg_available_extension_versions v JOIN pg_catalog.pg_available_extensions e ON e.name=v.name AND e.default_version=v.version WHERE v.name='pldbgapi'",&[]).await.map_err(err)?.get(0);
    if relocatable {
        client.batch_execute(r#"CREATE SCHEMA "Debug Tools";
            CREATE EXTENSION pldbgapi WITH SCHEMA "Debug Tools";
            CREATE FUNCTION public.pldbg_create_listener() RETURNS int LANGUAGE sql AS 'SELECT -1';"#).await.map_err(err)?;
    } else {
        client
            .batch_execute("CREATE EXTENSION pldbgapi")
            .await
            .map_err(err)?;
    }
    // Unqualified composite lookups in the extension must not see the
    // caller's temporary relations, even when pg_temp normally comes first.
    client
        .batch_execute(
            "CREATE TEMP TABLE breakpoint (func boolean, linenumber integer, targetname text);
         SET search_path = public, pg_catalog",
        )
        .await
        .map_err(err)?;
    let original_path = search_path(&client).await?;
    assert!(Wait.resolve(&client).await.is_err());
    client
        .batch_execute(
            "CREATE FUNCTION public.debug_probe(seed int) RETURNS int LANGUAGE plpgsql AS $$
DECLARE n integer;
BEGIN
    n := seed + 1;
    n := n * 2;
    RETURN n;
END;
$$",
        )
        .await
        .map_err(err)?;
    let row = target
        .query(&Targets.resolve(&target).await?, &[])
        .await
        .map_err(err)?
        .into_iter()
        .find(|r| r.get::<_, &str>("routine") == "debug_probe")
        .ok_or("Missing debug target")?;
    let pid = row.get::<_, i32>("target_pid").to_string();
    let oid = row.get::<_, u32>("function_oid").to_string();
    let listen = Listen
        .resolve(&client)
        .await?
        .replace(":function_oid", "$1")
        .replace(":target_pid", "$2");
    client
        .query_one(&listen, &[&oid, &pid])
        .await
        .map_err(err)?;
    let call =
        tokio::spawn(async move { target.query_one("SELECT public.debug_probe(20)", &[]).await });
    let location = client
        .query_one(&Wait.resolve(&client).await?, &[])
        .await
        .map_err(err)?;
    assert_eq!(location.get::<_, u32>("func").to_string(), oid);
    assert_eq!(search_path(&client).await?, original_path);
    let source = client
        .query(
            &Source
                .resolve(&client)
                .await?
                .replace(":function_oid", "$1"),
            &[&oid],
        )
        .await
        .map_err(err)?;
    let stop = source
        .iter()
        .find(|r| r.get::<_, &str>("source").contains("RETURN n"))
        .ok_or("Missing return line")?
        .get::<_, i64>("line")
        .to_string();
    let breakpoint = |statement: String| {
        statement
            .replace(":function_oid", "$1")
            .replace(":line", "$2")
    };
    assert!(client
        .query_one(&breakpoint(Add.resolve(&client).await?), &[&oid, &stop])
        .await
        .map_err(err)?
        .get::<_, bool>(0));
    assert!(!client
        .query(&Breakpoints.resolve(&client).await?, &[])
        .await
        .map_err(err)?
        .is_empty());
    client
        .query_one(&StepOver.resolve(&client).await?, &[])
        .await
        .map_err(err)?;
    assert!(!client
        .query(&Stack.resolve(&client).await?, &[])
        .await
        .map_err(err)?
        .is_empty());
    client
        .query_one(
            &SelectFrame.resolve(&client).await?.replace(":frame", "$1"),
            &[&"0"],
        )
        .await
        .map_err(err)?;
    let vars = client
        .query(&Variables.resolve(&client).await?, &[])
        .await
        .map_err(err)?;
    assert!(vars.iter().any(
        |r| r.get::<_, &str>("name") == "n" && r.get::<_, Option<&str>>("value") == Some("21")
    ));
    client
        .query_one(&StepInto.resolve(&client).await?, &[])
        .await
        .map_err(err)?;
    assert!(client
        .query_one(&breakpoint(Remove.resolve(&client).await?), &[&oid, &stop])
        .await
        .map_err(err)?
        .get::<_, bool>(0));
    // pldebugger may signal end of target as a server exception.
    let _ = client.query(&Continue.resolve(&client).await?, &[]).await;
    let row = call.await.map_err(|e| e.to_string())?.map_err(err)?;
    assert_eq!(row.get::<_, i32>(0), 42);
    assert_eq!(search_path(&client).await?, original_path);
    if relocatable {
        client
            .batch_execute(
                r#"CREATE SCHEMA relocated; ALTER EXTENSION pldbgapi SET SCHEMA relocated"#,
            )
            .await
            .map_err(err)?;
        assert!(Stack.resolve(&client).await.is_err());
    }
    Ok(())
}
