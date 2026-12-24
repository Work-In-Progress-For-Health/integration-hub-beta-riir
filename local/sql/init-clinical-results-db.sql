-- The Clinical_Results database for the LIMS -> TRRR flow (`db-sender` with
-- DB_PROCEDURE_TYPE=trrr, spec/10-senders.md section 7.10).
--
-- From upstream `mock_receivers/db_mock_receiver/sql/init.sql` (#458). Azure SQL Edge ships no
-- `sqlcmd` (spec/18-deployment.md 5.3.5), so nothing runs this on start-up: apply it by hand or
-- from a test, as `init-drs-db.sql`. Idempotent. The parameter list must match `crates/db-sender/src/trrr.rs`.

-- =============================================================================================
-- Mock TRRR "Clinical_Results" database for local testing of senders/db_sender_trrr
-- (lims-to-trrr flow). Independent of DRS above.
-- =============================================================================================
USE master;
GO

IF NOT EXISTS (SELECT name FROM sys.databases WHERE name = 'Clinical_Results')
BEGIN
    CREATE DATABASE Clinical_Results;
END;
GO

USE [Clinical_Results];
GO

-- Receives the LIMS -> NHS identifier associations written by db_sender_trrr.
IF OBJECT_ID('dbo.TRRRIdentifierUpdate', 'U') IS NULL
BEGIN
    CREATE TABLE dbo.TRRRIdentifierUpdate (
        Id                             INT IDENTITY(1,1) NOT NULL CONSTRAINT PK_TRRRIdentifierUpdate PRIMARY KEY CLUSTERED,
        LIMSIdentifier                 VARCHAR(100)      NOT NULL,
        NewIdentifier                  VARCHAR(100)      NOT NULL,
        NewIdentifierAssigningAuthority VARCHAR(50)      NOT NULL,
        ReceivedUtc                    DATETIME2(7)      NOT NULL CONSTRAINT DF_TRRRIdentifierUpdate_ReceivedUtc DEFAULT (SYSUTCDATETIME())
    );
END;
GO

-- Receives the patient merge (superseded -> replacement identifier) requests written by db_sender_trrr
-- for ADT^A40 messages.
IF OBJECT_ID('dbo.TRRRIdentifierMerge', 'U') IS NULL
BEGIN
    CREATE TABLE dbo.TRRRIdentifierMerge (
        Id                              INT IDENTITY(1,1) NOT NULL CONSTRAINT PK_TRRRIdentifierMerge PRIMARY KEY CLUSTERED,
        OldIdentifier                   VARCHAR(100)      NOT NULL,
        OldIdentifierAssigningAuthority VARCHAR(50)       NOT NULL,
        NewIdentifier                   VARCHAR(100)      NOT NULL,
        NewIdentifierAssigningAuthority VARCHAR(50)       NOT NULL,
        ReceivedUtc                     DATETIME2(7)      NOT NULL CONSTRAINT DF_TRRRIdentifierMerge_ReceivedUtc DEFAULT (SYSUTCDATETIME())
    );
END;
GO

-- Superseded by dbo.spProcessIdUpdate (upstream #467); dropped so an existing database does not keep
-- stale procedures. dbo.spProcessResult is TRRR's results procedure, not the identifier update one.
DROP PROCEDURE IF EXISTS dbo.TRRRIDUpdate;
DROP PROCEDURE IF EXISTS dbo.TRRRIDMerge;
DROP PROCEDURE IF EXISTS dbo.spProcessResult;
GO

-- TRRR processes both request types through one procedure, called positionally by `db-sender`
-- (spec/10-senders.md section 7.10):
--   NHS_ID_UPDATE (3 args): LIMSIdentifier, NewIdentifier, NewIdentifierAssigningAuthority
--   MERGE         (4 args): OldIdentifier, OldIdentifierAssigningAuthority, NewIdentifier,
--                           NewIdentifierAssigningAuthority
-- The mock tells them apart by whether the 4th argument was supplied and writes to the matching table.
-- Arguments may be blank when the source message did not map them; all are text and are stored
-- exactly as received (leading zeroes retained).
-- A new identifier of MOCK_ERROR (@Param2 for NHS_ID_UPDATE, @Param3 for MERGE) raises a SQL error
-- and stores nothing (upstream #528), so a test can reach the path where `db-sender` dead-letters.
CREATE OR ALTER PROCEDURE dbo.spProcessIdUpdate
    @Param1 VARCHAR(100),
    @Param2 VARCHAR(100),
    @Param3 VARCHAR(100),
    @Param4 VARCHAR(50) = NULL
AS
BEGIN
    SET NOCOUNT ON;

    IF (@Param4 IS NULL AND @Param2 = 'MOCK_ERROR') OR (@Param4 IS NOT NULL AND @Param3 = 'MOCK_ERROR')
    BEGIN
        THROW 50001, 'Mock SQL error requested by MOCK_ERROR', 1;
    END;

    BEGIN TRY
        IF @Param4 IS NULL
            INSERT INTO dbo.TRRRIdentifierUpdate (LIMSIdentifier, NewIdentifier, NewIdentifierAssigningAuthority)
            VALUES (@Param1, @Param2, @Param3);
        ELSE
            INSERT INTO dbo.TRRRIdentifierMerge
                (OldIdentifier, OldIdentifierAssigningAuthority, NewIdentifier, NewIdentifierAssigningAuthority)
            VALUES (@Param1, @Param2, @Param3, @Param4);
    END TRY
    BEGIN CATCH
        THROW;
    END CATCH;
END
GO
