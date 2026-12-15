import { useState, type FormEvent } from 'react';
import { useNavigate } from 'react-router';
import { useMutation, useQuery, useQueryClient } from '@tanstack/react-query';
import { errorMessage, isApiError } from '../../api/client';
import { authApi } from '../../api/endpoints';
import { keys } from '../../api/queries';
import { asset } from '../../base';
import { Button } from '../../components/Button';
import { Banner } from '../../components/Feedback';
import { FormField, TextInput } from '../../components/Form';
import { Spinner } from '../../components/Spinner';
import styles from '../auth/AuthPage.module.css';

const MIN_PASSWORD = 8;

/** `/invite/:token`: join with an invite link, or set a new password with a reset link. */
export function InvitePage({ token }: { token: string }) {
  const client = useQueryClient();
  const navigate = useNavigate();
  const check = useQuery({ queryKey: ['invite', token], queryFn: () => authApi.checkInvite(token), retry: false });
  const [username, setUsername] = useState('');
  const [displayName, setDisplayName] = useState<string | null>(null);
  const [password, setPassword] = useState('');
  const [confirm, setConfirm] = useState('');
  const [touched, setTouched] = useState(false);

  const isReset = check.data?.purpose === 'reset';
  const shownName = displayName ?? check.data?.displayName ?? '';

  const submit = useMutation({
    mutationFn: () =>
      authApi.acceptInvite(
        isReset
          ? { token, password }
          : { token, username: username.trim(), displayName: shownName.trim() || undefined, password },
      ),
    meta: { silent: true },
    onSuccess: async () => {
      client.removeQueries({ predicate: (q) => q.queryKey[0] !== keys.authState[0] });
      await client.invalidateQueries({ queryKey: keys.authState });
      void navigate(isReset ? '/library' : '/accounts?welcome=1', { replace: true });
    },
  });

  const passwordError = touched && password.length < MIN_PASSWORD ? `At least ${MIN_PASSWORD} characters.` : null;
  const confirmError = touched && confirm !== password ? 'The passwords do not match.' : null;
  const usernameTaken = isApiError(submit.error) && submit.error.field === 'username';
  const usernameError = isReset
    ? null
    : touched && !username.trim()
      ? 'Choose a username.'
      : usernameTaken
        ? errorMessage(submit.error)
        : null;

  const onSubmit = (e: FormEvent) => {
    e.preventDefault();
    setTouched(true);
    if (password.length < MIN_PASSWORD || confirm !== password) return;
    if (!isReset && !username.trim()) return;
    submit.mutate();
  };

  return (
    <main className={styles.page}>
      <div className={styles.panel}>
        <div className={styles.brand}>
          <img src={asset('favicon.svg')} alt="" width={56} height={56} />
          <h1 className={styles.title}>
            {check.isPending ? 'LibriSync' : isReset ? 'Choose a new password' : 'Join the family library'}
          </h1>
          {check.data && (
            <p className={styles.subtitle}>
              {isReset
                ? `Set a new password for ${check.data.username ?? 'your account'}.`
                : 'Create your sign-in. Next you can connect your own Audible or other store accounts; your books join the shared library, and you can disconnect any time.'}
            </p>
          )}
        </div>

        {check.isPending ? (
          <Spinner size={24} label="Checking the link" />
        ) : check.isError ? (
          <Banner tone="danger" title="This link doesn't work">
            {errorMessage(check.error)}
          </Banner>
        ) : (
          <form className={styles.form} onSubmit={onSubmit} noValidate>
            {submit.error && !usernameTaken && <Banner tone="danger" title={errorMessage(submit.error)} />}
            {!isReset && (
              <>
                <FormField label="Your name" hint="Shown to the family, e.g. on books from your library.">
                  {(p) => (
                    <TextInput {...p} autoComplete="name" value={shownName} onChange={(e) => setDisplayName(e.target.value)} />
                  )}
                </FormField>
                <FormField label="Username" hint="What you sign in with." error={usernameError}>
                  {(p) => (
                    <TextInput
                      {...p}
                      autoComplete="username"
                      autoCapitalize="none"
                      spellCheck={false}
                      autoFocus
                      value={username}
                      onChange={(e) => setUsername(e.target.value)}
                    />
                  )}
                </FormField>
              </>
            )}
            <FormField label="Password" hint={`At least ${MIN_PASSWORD} characters.`} error={passwordError}>
              {(p) => (
                <TextInput
                  {...p}
                  type="password"
                  autoComplete="new-password"
                  autoFocus={isReset}
                  value={password}
                  onChange={(e) => setPassword(e.target.value)}
                />
              )}
            </FormField>
            <FormField label="Confirm password" error={confirmError}>
              {(p) => (
                <TextInput {...p} type="password" autoComplete="new-password" value={confirm} onChange={(e) => setConfirm(e.target.value)} />
              )}
            </FormField>
            <Button type="submit" variant="primary" size="lg" loading={submit.isPending}>
              {isReset ? 'Set password and sign in' : 'Create my account'}
            </Button>
          </form>
        )}
      </div>
    </main>
  );
}
