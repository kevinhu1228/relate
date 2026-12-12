(ns jepsen.relate.http-tx-scenarios
  "The HTTP managed-transaction scenarios (REL8-3451): the cases a
  random Jepsen history cannot pin, driven deterministically over the
  four tx routes (ADR-0237, ADR-0435; docs/api/http/spec.md):

    1. happy       begin (with a statement) → run → commit: 201, 200, 200
                   and the write is visible to an auto-commit read
    2. rollback    begin → DELETE: 201, 202 and nothing persisted
    3. busy lease  a slow statement holds the lease; a concurrent run,
                   commit or rollback on the same id answers the generic
                   404/42000; the slow statement still completes and
                   the transaction is usable and commits afterwards
    4. expiry      an id idle past the server's idle timeout answers
                   404 with 42N90 (or the generic 42000 when an earlier
                   operation's sweep already reclaimed it), and the id
                   is gone for good: the next use is 404/42000

  The expiry case needs a short idle timeout on the DB node
  (RELATE_TX_IDLE_TIMEOUT_SECS, wired through docker-compose.yml); the
  wrapper run-http-tx.sh sets it. Run (control container, DB up):

    clojure -M:http-tx [http-uri user password idle-timeout-secs]

  Exit 0 = every scenario held; 1 = a scenario failed (printed)."
  (:require [jepsen.relate.http-client :as hc]))

(def ^:private scenario-label "TxScenario")

(def ^:private slow-statement
  "A statement long enough to hold the lease while a second request
  arrives: a 4M-row cross product folded to one count."
  "UNWIND range(1, 2000) AS a UNWIND range(1, 2000) AS b RETURN count(*) AS n")

(defn- check!
  "Records one assertion; returns true when it held."
  [failures label ok? detail]
  (if ok?
    (println "  ok  " label)
    (do (println "  FAIL" label "—" detail)
        (swap! failures conj label)))
  ok?)

(defn- count-rows
  "The auto-commit count of this run's scenario nodes with `id`."
  [conn id]
  (-> (hc/post-statement! conn
                          (str "MATCH (n:" scenario-label " {id: $id}) RETURN count(n) AS n")
                          {"id" id})
      (get-in [:data :values 0 0])))

(defn- error-code [body] (get-in body [:errors 0 :code]))

(defn- happy! [conn failures stamp]
  (println "== happy path")
  (let [id    (str stamp "-happy")
        begun (hc/tx-begin* conn (str "CREATE (:" scenario-label " {id: $id})") {"id" id})
        tx    (hc/tx-id (:body begun))]
    (check! failures "begin answers 201 with a transaction id"
            (and (= 201 (:status begun)) tx) (pr-str begun))
    (let [run (hc/tx-run* conn tx (str "MATCH (n:" scenario-label " {id: $id}) RETURN count(n) AS n")
                          {"id" id})]
      (check! failures "run sees the transaction's own write"
              (and (= 200 (:status run))
                   (= 1 (get-in (:body run) [:data :values 0 0])))
              (pr-str run)))
    (check! failures "the write is invisible before commit"
            (= 0 (count-rows conn id)) "visible too early")
    (let [done (hc/tx-commit* conn tx)]
      (check! failures "commit answers 200" (= 200 (:status done)) (pr-str done)))
    (check! failures "the write is visible after commit"
            (= 1 (count-rows conn id)) "not visible")))

(defn- rollback! [conn failures stamp]
  (println "== rollback")
  (let [id    (str stamp "-rollback")
        begun (hc/tx-begin* conn (str "CREATE (:" scenario-label " {id: $id})") {"id" id})
        tx    (hc/tx-id (:body begun))
        gone  (hc/tx-rollback* conn tx)]
    (check! failures "rollback answers 202" (= 202 (:status gone)) (pr-str gone))
    (check! failures "nothing persisted" (= 0 (count-rows conn id)) "write survived")
    (let [again (hc/tx-commit* conn tx)]
      (check! failures "a closed id answers 404/42000"
              (and (= 404 (:status again)) (= "42000" (error-code (:body again))))
              (pr-str again)))))

(defn- busy! [conn failures stamp]
  (println "== concurrent lease")
  (let [id    (str stamp "-busy")
        begun (hc/tx-begin* conn (str "CREATE (:" scenario-label " {id: $id})") {"id" id})
        tx    (hc/tx-id (:body begun))
        slow  (future (hc/tx-run* conn tx slow-statement nil))]
    (Thread/sleep 400)
    (let [run (hc/tx-run* conn tx "RETURN 1 AS one" nil)
          done (hc/tx-commit* conn tx)
          gone (hc/tx-rollback* conn tx)]
      (check! failures "a concurrent run answers 404/42000 while the lease is out"
              (and (= 404 (:status run)) (= "42000" (error-code (:body run))))
              (pr-str run))
      (check! failures "a concurrent commit answers 404/42000"
              (and (= 404 (:status done)) (= "42000" (error-code (:body done))))
              (pr-str done))
      (check! failures "a concurrent rollback answers 404/42000"
              (and (= 404 (:status gone)) (= "42000" (error-code (:body gone))))
              (pr-str gone)))
    (let [slow-result @slow]
      (check! failures "the slow statement still completes with 200"
              (= 200 (:status slow-result)) (pr-str slow-result)))
    (let [done (hc/tx-commit* conn tx)]
      (check! failures "the transaction survived the refused calls and commits"
              (= 200 (:status done)) (pr-str done)))
    (check! failures "its write is visible" (= 1 (count-rows conn id)) "missing")))

(defn- expiry! [conn failures stamp idle-secs]
  (println (str "== idle expiry (" idle-secs "s)"))
  (let [id    (str stamp "-expiry")
        begun (hc/tx-begin* conn (str "CREATE (:" scenario-label " {id: $id})") {"id" id})
        tx    (hc/tx-id (:body begun))]
    (check! failures "begin advertises an expiry"
            (some? (get-in (:body begun) [:transaction :expires]))
            (pr-str (:body begun)))
    (Thread/sleep (long (* 1000 (+ idle-secs 1))))
    (let [late (hc/tx-run* conn tx "RETURN 1 AS one" nil)]
      (check! failures "an idle-expired id answers 404 with 42N90 (or 42000 if swept)"
              (and (= 404 (:status late))
                   (contains? #{"42N90" "42000"} (error-code (:body late))))
              (pr-str late)))
    (let [again (hc/tx-commit* conn tx)]
      (check! failures "the expired id is gone for good: 404/42000"
              (and (= 404 (:status again)) (= "42000" (error-code (:body again))))
              (pr-str again)))
    (check! failures "the expired transaction's write was rolled back"
            (= 0 (count-rows conn id)) "write survived expiry")))

(defn -main
  [& args]
  (when (contains? (set args) "--help")
    (println "usage: clojure -M:http-tx [http-uri user password idle-timeout-secs]")
    (System/exit 0))
  (let [[uri user password idle] (case (count args)
                                   0 ["http://db:7474" "jepsen" "jepsen" "2"]
                                   4 args
                                   (do (println "expected 0 or 4 args:"
                                                "[http-uri user password idle-timeout-secs]")
                                       (System/exit 254)))
        idle-secs (parse-long idle)
        conn      (hc/conn* uri user password)
        failures  (atom [])
        stamp     (str "s" (System/currentTimeMillis))]
    (hc/probe! uri user password)
    (happy! conn failures stamp)
    (rollback! conn failures stamp)
    (busy! conn failures stamp)
    (expiry! conn failures stamp idle-secs)
    (if (empty? @failures)
      (do (println "\nall scenarios held") (System/exit 0))
      (do (println "\nFAILED:" @failures) (System/exit 1)))))
